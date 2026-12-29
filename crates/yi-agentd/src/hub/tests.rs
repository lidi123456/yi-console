use super::failover::{exhausted_reset, resume_decision};
use super::models::SessionModels;
use super::terminal::norm_cwd;
use super::worktree::resolve_branch_slug_cli_target;
use super::*;

#[test]
fn turning_computer_use_off_changes_the_mcp_fingerprint() {
    assert_ne!(mcp_fingerprint(&[], true), mcp_fingerprint(&[], false));
    assert_eq!(mcp_fingerprint(&[], false), crate::mcp::fingerprint(&[]));
}

fn run(sid: &str, cwd: &str, start: i64, end: Option<i64>, resumed: bool, pids: &[u32]) -> RunRef {
    RunRef {
        sid: sid.into(),
        cwd: norm_cwd(cwd),
        run: TermRun { gen: 0, start, end, resumed, pids: pids.iter().copied().collect() },
    }
}
fn cand(id: &str, cwd: &str, started: i64, updated: i64, pid: Option<u32>) -> crate::history::TermCandidate {
    crate::history::TermCandidate { id: id.into(), cwd: cwd.into(), started, pid, updated }
}

/// Times (s) from the runs measured with codex 0.163.0 on Windows
#[test]
fn codex_owner_by_creation_time() {
    let s = |x: f64| (x * 1000.0) as i64;
    // Two sessions 7 s apart in one directory; A talked first, so "newest in the directory" swapped them
    let runs = vec![
        run("A", r"D:\w\par", s(8.7), Some(s(60.0)), false, &[]),
        run("B", "d:/w/par/", s(16.3), Some(s(62.0)), false, &[]),
    ];
    let cands = vec![cand("ra", r"D:\w\par", s(11.1), s(78.0), None), cand("rb", r"D:\w\par", s(18.6), s(69.0), None)];
    let o = match_runs_by_start_window(&runs, &cands);
    assert_eq!(o.get("ra").map(String::as_str), Some("A"));
    assert_eq!(o.get("rb").map(String::as_str), Some("B"));

    // Launched within the same second: can't tell, so neither is assigned
    let runs = vec![run("A", "/w", s(0.0), None, false, &[]), run("B", "/w", s(0.5), None, false, &[])];
    let o = match_runs_by_start_window(&runs, &[cand("r1", "/w", s(3.0), 1, None), cand("r2", "/w", s(3.4), 1, None)]);
    assert!(o.is_empty(), "{o:?}");

    // /new 30 s into the only run in the directory: also this session's
    let runs = vec![run("A", "/w", s(0.0), None, false, &[])];
    let o = match_runs_by_start_window(&runs, &[cand("r1", "/w", s(2.5), 1, None), cand("r2", "/w", s(40.0), 2, None)]);
    assert_eq!(o.len(), 2);

    // /new while another session runs in the same directory: ambiguous
    let runs = vec![run("A", "/w", s(0.0), None, false, &[]), run("B", "/w", s(10.0), None, false, &[])];
    let o = match_runs_by_start_window(&runs, &[cand("ra", "/w", s(2.5), 1, None), cand("rb", "/w", s(12.5), 1, None), cand("rn", "/w", s(90.0), 1, None)]);
    assert_eq!(o.get("ra").map(String::as_str), Some("A"));
    assert_eq!(o.get("rb").map(String::as_str), Some("B"));
    assert!(!o.contains_key("rn"));

    // A `codex resume` run creates nothing at startup, so a session started next to it belongs to the other run
    let runs = vec![run("A", "/w", s(0.0), None, true, &[]), run("B", "/w", s(5.0), None, false, &[])];
    let o = match_runs_by_start_window(&runs, &[cand("rb", "/w", s(7.5), 1, None)]);
    assert_eq!(o.get("rb").map(String::as_str), Some("B"));

    // Other directories, and sessions started after the run ended, don't count
    let runs = vec![run("A", "/w", s(0.0), Some(s(20.0)), false, &[])];
    let o = match_runs_by_start_window(&runs, &[cand("x", "/other", s(2.0), 1, None), cand("y", "/w", s(40.0), 1, None)]);
    assert!(o.is_empty(), "{o:?}");
}

#[test]
fn kiro_owned_by_lock_pid() {
    let runs = vec![run("A", r"D:\w\k", 1000, Some(90_000), false, &[36436, 16300, 48656]), run("A", r"D:\w\k", 100_000, None, true, &[35220])];
    let cands = vec![
        cand("first", r"D:\w\k", 2_000, 10, Some(48656)),
        cand("resumed", r"D:\w\k", 107_000, 20, Some(35220)),
        // Another session in the same directory
        cand("other", r"D:\w\k", 3_000, 30, Some(14192)),
        // Same pid, but the lock was written after that run ended (pid reused)
        cand("late", r"D:\w\k", 95_000, 40, Some(48656)),
    ];
    let mut ids: Vec<String> = match_runs_by_pid_lock(&runs, &cands).into_iter().map(|c| c.id).collect();
    ids.sort();
    assert_eq!(ids, ["first", "resumed"]);
}

fn user(t: &str) -> EventBody {
    EventBody::UserMessage { text: t.into(), images: vec![], origin: None }
}
fn reply(t: &str) -> EventBody {
    EventBody::AssistantText { id: t.into(), text: t.into() }
}

fn updates(rx: &mut broadcast::Receiver<Arc<Outbound>>) -> Vec<SessionInfo> {
    let mut out = vec![];
    while let Ok(m) = rx.try_recv() {
        if m.method == methods::EV_SESSION_UPDATED {
            out.push(serde_json::from_value(m.params.clone()).unwrap());
        }
    }
    out
}

fn tool_call(id: &str, name: &str, title: &str, files: &[&str]) -> EventBody {
    EventBody::ToolCall {
        id: id.into(),
        name: name.into(),
        title: title.into(),
        input: Value::Null,
        diffs: files.iter().map(|f| FileDiff { path: (*f).into(), old_text: None, new_text: None, unified: None }).collect(),
    }
}

fn say(hub: &Arc<Hub>, text: &str) {
    let rt = hub.get("s").unwrap();
    let info = hub.info("s").unwrap();
    hub.deliver(&rt, &info, text, vec![], vec![], None).unwrap();
}

#[test]
fn turn_info_tracks_start_files_and_end() {
    let (hub, em, _rx) = test_emitter();
    // Imported history (user messages and tool calls emitted without `deliver`) starts no turn
    em.event(user("old"));
    em.event(tool_call("0", "Edit", "x.rs", &["/w/x.rs"]));
    assert!(hub.info("s").unwrap().turn.is_none());

    let mut bus = hub.bus.subscribe();
    say(&hub, "go");
    let t = hub.info("s").unwrap().turn.unwrap();
    assert!(t.ended_at.is_none() && t.files_changed == 0);
    let started = t.started_at;

    em.event(tool_call("1", "Edit", "a.rs\nmore", &["/w/a.rs"]));
    em.event(tool_call("2", "Edit", "a.rs", &["/w/a.rs", "/w/b.rs"]));
    em.event(tool_call("3", "Bash", "cargo test", &[]));
    let t = hub.info("s").unwrap().turn.unwrap();
    assert_eq!(t.files_changed, 2);
    assert_eq!(t.activity.as_ref().map(|a| (a.name.as_str(), a.title.as_str())), Some(("Bash", "cargo test")));
    // Only the user message goes out: it restarts the throttle window, and the tool calls right after it fall
    // inside (no runtime here, so no trailing broadcast either)
    assert_eq!(updates(&mut bus).len(), 1);

    em.event(EventBody::TurnEnd { stop_reason: None, model: None });
    let t = hub.info("s").unwrap().turn.unwrap();
    assert!(t.ended_at.is_some() && t.activity.is_none());
    assert_eq!((t.started_at, t.files_changed), (started, 2));
    assert!(updates(&mut bus).last().and_then(|i| i.turn.as_ref()).is_some_and(|t| t.ended_at.is_some()));

    // The next message starts a new turn with a fresh file count
    say(&hub, "again");
    em.event(tool_call("4", "Edit", "c.rs", &["/w/c.rs"]));
    let t = hub.info("s").unwrap().turn.unwrap();
    assert!(t.ended_at.is_none());
    assert_eq!(t.files_changed, 1);

    // A process exit ends the turn, so the next message doesn't continue it
    em.event(EventBody::Status { status: SessionStatus::Exited, message: None, detail: None });
    assert!(hub.info("s").unwrap().turn.unwrap().ended_at.is_some());
}

#[test]
fn process_exit_does_not_update_session_time() {
    for (message, expected_status) in [
        (None, SessionStatus::Exited),
        (Some("process exited".into()), SessionStatus::Error),
    ] {
        let (hub, em, _rx) = test_emitter();
        em.event(EventBody::PermissionRequest {
            request_id: "request".into(),
            tool_name: "Bash".into(),
            title: "cargo test".into(),
            title_detail: None,
            input: Value::Null,
            options: vec![],
            questions: vec![],
        });
        let before_exit = 1;
        hub.get("s").unwrap().info.lock().unwrap().updated_at = before_exit;
        let mut bus = hub.bus.subscribe();

        em.exited(message);

        let info = hub.info("s").unwrap();
        assert_eq!(info.updated_at, before_exit);
        assert_eq!(info.status, expected_status);
        assert_eq!(info.pending_permissions, 0);
        let published = updates(&mut bus);
        assert_eq!(published.last().unwrap().status, expected_status);
        assert!(published.iter().all(|info| info.updated_at == before_exit));
        assert_eq!(hub.store.load_sessions().unwrap()[0].updated_at, before_exit);

        let events = hub.backlog("s", 0).unwrap();
        let exit = events.last().unwrap();
        assert!(matches!(exit.body, EventBody::Status { status, .. } if status == expected_status));
        assert_eq!(info.last_process_error_at, (expected_status == SessionStatus::Error).then_some(exit.ts));
    }
}

#[test]
fn qoder_plan_tracks_disk_changes_after_a_turn_ends() {
    let (hub, em, _rx) = test_emitter();
    test_set_tool(&hub, "s", ToolKind::Qoder);
    let config = tempfile::tempdir().unwrap();
    let native_id = uuid::Uuid::new_v4().to_string();
    hub.set_external_id("s", &native_id);
    let dir = config.path().join("tasks").join(native_id);
    std::fs::create_dir_all(&dir).unwrap();
    let task = dir.join("2.json");
    std::fs::write(dir.join("10.json"), r#"{"subject":"Second","status":"pending"}"#).unwrap();
    std::fs::write(&task, r#"{"subject":"First","status":"pending"}"#).unwrap();
    assert!(em.sync_native_plan_dir(config.path()));
    em.event(EventBody::TurnEnd { stop_reason: Some("end_turn".into()), model: None });

    // A poll can overlap a write, and the task list should keep its last complete snapshot.
    std::fs::write(&task, b"{").unwrap();
    assert!(em.sync_native_plan_dir(config.path()));
    std::fs::write(&task, r#"{"subject":"First","status":"completed"}"#).unwrap();
    assert!(em.sync_native_plan_dir(config.path()));
    assert!(em.sync_native_plan_dir(config.path()));

    let events = hub.backlog("s", 0).unwrap();
    assert_eq!(events.len(), 3);
    assert!(matches!(events[1].body, EventBody::TurnEnd { .. }));
    assert_eq!(events[2].body, EventBody::Plan {
        entries: vec![
            PlanEntry { content: "#2 First".into(), status: "completed".into() },
            PlanEntry { content: "#10 Second".into(), status: "pending".into() },
        ],
        session_scoped: true,
    });
    assert_eq!(hub.info("s").unwrap().status, SessionStatus::Idle);
}

#[test]
fn pending_brief_follows_the_oldest_request() {
    let (hub, em, _rx) = test_emitter();
    let req = |id: &str, input: Value, questions: Vec<Question>| EventBody::PermissionRequest {
        request_id: id.into(),
        tool_name: "Bash".into(),
        title: "Bash: run tests".into(),
        title_detail: None,
        input,
        options: vec![PermissionOption { id: "allow_once".into(), label: "Allow".into(), kind: "allow_once".into(), label_key: None }],
        questions,
    };
    em.event(req("r1", json!({ "command": ["bash", "-lc", "cargo test -p relay"] }), vec![]));
    em.event(req("r2", json!({ "file_path": "/w/a.rs" }), vec![]));
    let p = hub.info("s").unwrap().pending.unwrap();
    assert_eq!((p.request_id.as_str(), p.detail.as_deref(), p.detail_kind.as_deref()), ("r1", Some("cargo test -p relay"), Some("command")));
    assert_eq!(p.options.len(), 1);

    em.event(EventBody::PermissionResolved { request_id: "r1".into(), option_id: "allow_once".into(), answers: vec![] });
    let p = hub.info("s").unwrap().pending.unwrap();
    assert_eq!((p.request_id.as_str(), p.detail.as_deref(), p.detail_kind.as_deref()), ("r2", Some("/w/a.rs"), Some("file")));

    em.event(EventBody::PermissionResolved { request_id: "r2".into(), option_id: "allow_once".into(), answers: vec![] });
    assert!(hub.info("s").unwrap().pending.is_none());

    // Inside a turn, choosing a reject option is remembered on the turn; allowing isn't
    say(&hub, "go");
    let mut r4 = req("r4", json!({ "command": "rm -rf build" }), vec![]);
    if let EventBody::PermissionRequest { options, .. } = &mut r4 {
        options.push(PermissionOption { id: "reject_once".into(), label: "Deny".into(), kind: "reject_once".into(), label_key: None });
    }
    em.event(r4);
    em.event(EventBody::PermissionResolved { request_id: "r4".into(), option_id: "reject_once".into(), answers: vec![] });
    assert_eq!(hub.info("s").unwrap().turn.unwrap().rejected.as_deref(), Some("rm -rf build"));
    // The next turn starts clean
    em.event(EventBody::TurnEnd { stop_reason: None, model: None });
    say(&hub, "again");
    assert!(hub.info("s").unwrap().turn.unwrap().rejected.is_none());

    // Questions carry no detail or options: they are answered on the session page
    let q = Question {
        id: "q".into(), header: String::new(), question: "Which?".into(), options: vec![], multi_select: false, allow_other: true, secret: false,
    };
    em.event(req("r3", json!({ "command": "x" }), vec![q]));
    let p = hub.info("s").unwrap().pending.unwrap();
    assert!(p.question && p.detail.is_none() && p.options.is_empty());
}

#[test]
fn after_users_skips_synced_turns() {
    let evs = vec![user("1"), reply("a"), user("2"), reply("b"), user("3"), reply("c")];
    assert_eq!(count_users(&evs), 3);
    assert_eq!(after_users(evs.clone(), 2), vec![user("3"), reply("c")]);
    assert_eq!(after_users(evs.clone(), 0), evs);
    assert!(after_users(evs, 3).is_empty());
}

#[test]
fn model_choices_never_wait_for_cursor_and_only_switch_answers_fill_the_cache() {
    let (hub, em, _rx) = test_emitter();
    hub.get("s").unwrap().info.lock().unwrap().tool = ToolKind::Cursor;
    let opt = |id: &str, values: &[&str], current: &str| ModelConfigOption {
        id: id.into(), name: id.into(), category: "model_config".into(), description: String::new(),
        current_value: current.into(),
        options: values.iter().map(|v| yi_proto::ModelConfigValue { value: (*v).into(), name: (*v).into() }).collect(),
    };
    let grok = vec![opt("fast", &["false", "true"], "false"), opt("context", &["256k", "500k"], "256k")];
    em.model_config_confirmed("grok-4.7", grok.clone());
    // A cached model: parameters at once, with the model's defaults, and adjustable while Cursor is busy
    hub.set_model("s", "composer-2.5").unwrap();
    hub.set_model("s", "grok-4.7").unwrap();
    let i = hub.info("s").unwrap();
    assert!(!i.model_config_pending);
    assert_eq!(i.model_config_options.iter().map(|o| o.current_value.as_str()).collect::<Vec<_>>(), ["", ""]);
    hub.set_model_config("s", "fast", "true").unwrap();
    // Cursor's answer reports the old value; the user's choice is queued and stays
    em.model_config_confirmed("grok-4.7", grok.clone());
    let i = hub.info("s").unwrap();
    assert_eq!(i.model_config_options[0].current_value, "true");
    assert_eq!(i.model_config_options[1].current_value, "256k");
    // Picking the same model again keeps the choice; another model with Fast carries it over
    hub.set_model("s", "grok-4.7").unwrap();
    assert_eq!(hub.info("s").unwrap().model_config_options[0].current_value, "true");
    em.model_config_confirmed("grok-4.6", grok.clone());
    hub.set_model("s", "grok-4.6").unwrap();
    let i = hub.info("s").unwrap();
    assert_eq!((i.model_config_options[0].current_value.as_str(), i.model_config_options[1].current_value.as_str()), ("true", "256k"));
    // A model without Fast offers no Fast; a cold model waits only for its own parameters
    hub.set_model("s", "gemini-4-argon").unwrap();
    let i = hub.info("s").unwrap();
    assert!(i.model_config_pending && i.model_config_options.is_empty());
    assert!(hub.set_model_config("s", "fast", "true").is_err());
    // A late answer for the previous model fills the cache but doesn't touch the session
    em.model_config_confirmed("grok-4.7", grok.clone());
    assert_eq!(hub.info("s").unwrap().model.as_deref(), Some("gemini-4-argon"));
    assert!(hub.info("s").unwrap().model_config_pending);
    em.model_config_confirmed("gemini-4-argon", vec![opt("reasoning_effort", &["low", "high"], "low")]);
    let i = hub.info("s").unwrap();
    assert!(!i.model_config_pending);
    assert_eq!(i.model_config_options[0].id, "reasoning_effort");
    // The cache never keeps a session's values; an empty list is a known model without parameters
    assert_eq!(hub.store.model_config("grok-4.7").unwrap().unwrap()[0].current_value, "");
    em.model_config_confirmed("composer-2.5", vec![]);
    assert_eq!(hub.store.model_config("composer-2.5").unwrap(), Some(vec![]));
    // An empty answer never replaces known parameters
    em.model_config_confirmed("grok-4.7", vec![]);
    assert_eq!(hub.store.model_config("grok-4.7").unwrap().unwrap().len(), 2);
    // Old model strings carry their values into the cached parameters
    let legacy = hub
        .cached_config_for(&AgentId::builtin("cursor"), "grok-4.7[context=500k,fast=true]")
        .unwrap();
    assert_eq!(legacy.iter().map(|o| o.current_value.as_str()).collect::<Vec<_>>(), ["true", "500k"]);
    // A failed switch stops the waiting and keeps the choice
    hub.set_model("s", "cold").unwrap();
    em.model_config_settled();
    let i = hub.info("s").unwrap();
    assert_eq!(i.model.as_deref(), Some("cold"));
    assert!(!i.model_config_pending);
}

#[test]
fn switching_to_model_without_effort_clears_previous_effort() {
    let (hub, em, mut rx) = test_emitter();
    // spec_for resolves the tool binary; point it at a stub so the test doesn't need agy installed
    let tmp = tempfile::tempdir().unwrap();
    let fake_agy = tmp.path().join("agy");
    std::fs::write(&fake_agy, "").unwrap();
    hub.settings.write().unwrap().tools.insert(
        "antigravity".into(),
        yi_proto::ToolOverride {
            command: fake_agy.display().to_string(),
            ..Default::default()
        },
    );
    hub.get("s").unwrap().info.lock().unwrap().tool = ToolKind::Antigravity;
    let model = |id: &str, efforts: &[&str]| ModelOption {
        id: id.into(),
        name: id.into(),
        description: String::new(),
        resolved: String::new(),
        efforts: efforts.iter().map(|s| (*s).into()).collect(),
        default_effort: if efforts.contains(&"medium") { "medium".into() } else { String::new() },
    };
    em.models(vec![
        model("gemini-4-neon", &["low", "medium", "high", "xhigh"]),
        model("gemini-4-argon", &["low", "medium", "high"]),
        model("gemini-pro-orchestrator-neon", &[]),
    ]);

    // Select a model and thinking level, then switch to another model that supports the same level -> preserved
    hub.set_model("s", "gemini-4-neon").unwrap();
    hub.set_effort("s", "high").unwrap();
    assert_eq!(hub.info("s").unwrap().effort.as_deref(), Some("high"));
    hub.set_model("s", "gemini-4-argon").unwrap();
    assert_eq!(hub.info("s").unwrap().effort.as_deref(), Some("high"));

    // Drain earlier commands before checking commands for clearing
    while rx.try_recv().is_ok() {}

    // Switch to a model with no thinking levels -> effort is cleared and adapter is told to clear it
    hub.set_model("s", "gemini-pro-orchestrator-neon").unwrap();
    assert_eq!(hub.info("s").unwrap().effort, None);
    assert!(matches!(rx.try_recv().unwrap(), AdapterCmd::SetModel(m) if m == "gemini-pro-orchestrator-neon"));
    assert!(matches!(rx.try_recv().unwrap(), AdapterCmd::SetEffort(e) if e.is_empty()));

    // Explicitly setting an effort on a model without thinking levels is rejected; clearing is allowed
    assert!(hub.set_effort("s", "medium").is_err());
    hub.set_effort("s", "").unwrap();

    // Switching from xhigh -> model that only offers low/medium/high also clears effort
    hub.set_model("s", "gemini-4-neon").unwrap();
    hub.set_effort("s", "xhigh").unwrap();
    assert_eq!(hub.info("s").unwrap().effort.as_deref(), Some("xhigh"));
    hub.set_model("s", "gemini-4-argon").unwrap();
    assert_eq!(hub.info("s").unwrap().effort, None);

    // Stale saved effort on a model without thinking levels is sanitized when models arrive
    hub.get("s").unwrap().info.lock().unwrap().model = Some("gemini-pro-orchestrator-neon".into());
    hub.get("s").unwrap().info.lock().unwrap().effort = Some("medium".into());
    let spec = hub.spec_for(&hub.info("s").unwrap(), false, 120, 32).unwrap();
    assert_eq!(spec.effort, None);
    em.models(vec![
        model("gemini-4-neon", &["low", "medium", "high", "xhigh"]),
        model("gemini-pro-orchestrator-neon", &[]),
    ]);
    assert_eq!(hub.info("s").unwrap().effort, None);
}

#[test]
fn opencode_effort_validation_sanitization_and_stale_cache_probe() {
    let (hub, em, mut rx) = test_emitter();
    hub.get("s").unwrap().info.lock().unwrap().tool = ToolKind::Opencode;
    let model = |id: &str, efforts: &[&str]| ModelOption {
        id: id.into(),
        name: id.into(),
        description: String::new(),
        resolved: String::new(),
        efforts: efforts.iter().map(|s| (*s).into()).collect(),
        default_effort: String::new(),
    };

    // A stale pre-effort cached OpenCode list (all empty efforts) triggers one probe until marked attempted/swept
    hub.remember_models_for(
        ToolKind::Opencode,
        None,
        &[
            model("google-ai-plan/gemini-4-hydrogen", &[]),
            model("opencode/big-pickle", &[]),
        ],
    );
    assert!(hub.needs_models_probe(ToolKind::Opencode, None));

    // A live session populating ONLY one model's efforts does NOT satisfy full sweep: needs_models_probe stays true
    em.merge_models_with_cached_efforts(
        vec![
            model("google-ai-plan/gemini-4-hydrogen", &["low", "medium", "high", "xhigh"]),
            model("google-ai-plan/gemini-4-carbon", &[]),
            model("opencode/big-pickle", &[]),
        ],
        Some("google-ai-plan/gemini-4-hydrogen"),
        false,
    );
    assert!(
        hub.needs_models_probe(ToolKind::Opencode, None),
        "single-model live write must not suppress full effort sweep for remaining models"
    );

    // Partial/failed attempt suppresses repeat probes in this daemon run without persisting full sweep
    let opencode_id = AgentId::builtin("opencode");
    hub.on_probe_result_for(&opencode_id, false);
    assert!(!hub.needs_models_probe(ToolKind::Opencode, None));
    assert_eq!(hub.store.meta_get(crate::agents::opencode::META_EFFORTS_SWEPT).unwrap(), None);

    // Complete sweep persists the marker in SQLite `daemon_meta`
    hub.on_probe_result_for(&opencode_id, true);
    assert_eq!(hub.store.meta_get(crate::agents::opencode::META_EFFORTS_SWEPT).unwrap().as_deref(), Some("1"));

    // Populate per-model efforts
    em.models(vec![
        model("google-ai-plan/gemini-4-hydrogen", &["low", "medium", "high", "xhigh"]),
        model("google-ai-plan/gemini-4-carbon", &["low", "medium", "high"]),
        model("opencode/big-pickle", &[]),
    ]);
    assert!(!hub.needs_models_probe(ToolKind::Opencode, None));

    // Partial sweep truncation: only `big-pickle` and `carbon` were inspected (`carbon` now has no efforts),
    // while `hydrogen` was NOT reached (returned with empty `efforts`).
    // `hydrogen` must preserve its cached efforts AND active sessions on `hydrogen` must keep their effort!
    hub.set_model("s", "google-ai-plan/gemini-4-hydrogen").unwrap();
    hub.set_effort("s", "xhigh").unwrap();
    while rx.try_recv().is_ok() {}
    let inspected = HashSet::from([
        "google-ai-plan/gemini-4-carbon".to_string(),
        "opencode/big-pickle".to_string(),
    ]);
    let effective = hub.apply_refreshed_models_with_scope(
        ToolKind::Opencode,
        None,
        &[
            model("google-ai-plan/gemini-4-hydrogen", &[]),
            model("google-ai-plan/gemini-4-carbon", &[]),
            model("opencode/big-pickle", &[]),
        ],
        Some(&inspected),
    );
    let hyd = effective.iter().find(|m| m.id == "google-ai-plan/gemini-4-hydrogen").unwrap();
    assert_eq!(hyd.efforts, vec!["low", "medium", "high", "xhigh"]);
    let carb = effective.iter().find(|m| m.id == "google-ai-plan/gemini-4-carbon").unwrap();
    assert!(carb.efforts.is_empty(), "inspected model's empty efforts are authoritative");
    assert_eq!(hub.info("s").unwrap().effort.as_deref(), Some("xhigh"));
    assert!(rx.try_recv().is_err(), "partial sweep must not send SetEffort(\"\") for uninspected model");

    // Restore carbon efforts and test normal switching/validation
    em.models(vec![
        model("google-ai-plan/gemini-4-hydrogen", &["low", "medium", "high", "xhigh"]),
        model("google-ai-plan/gemini-4-carbon", &["low", "medium", "high"]),
        model("opencode/big-pickle", &[]),
    ]);

    // Supported effort is accepted and carried across compatible models
    hub.set_model("s", "google-ai-plan/gemini-4-hydrogen").unwrap();
    hub.set_effort("s", "high").unwrap();
    assert_eq!(hub.info("s").unwrap().effort.as_deref(), Some("high"));
    hub.set_model("s", "google-ai-plan/gemini-4-carbon").unwrap();
    assert_eq!(hub.info("s").unwrap().effort.as_deref(), Some("high"));

    // Unsupported effort for carbon (`xhigh`) is rejected
    assert!(hub.set_effort("s", "xhigh").is_err());

    // Switching from hydrogen/xhigh to big-pickle clears effort and sends SetEffort("")
    hub.set_model("s", "google-ai-plan/gemini-4-hydrogen").unwrap();
    hub.set_effort("s", "xhigh").unwrap();
    while rx.try_recv().is_ok() {}
    hub.set_model("s", "opencode/big-pickle").unwrap();
    assert_eq!(hub.info("s").unwrap().effort, None);
    assert!(matches!(rx.try_recv().unwrap(), AdapterCmd::SetModel(m) if m == "opencode/big-pickle"));
    assert!(matches!(rx.try_recv().unwrap(), AdapterCmd::SetEffort(e) if e.is_empty()));

    // Setting effort on a model without effort options is rejected; clearing is allowed
    assert!(hub.set_effort("s", "low").is_err());
    hub.set_effort("s", "").unwrap();
}

#[tokio::test]
async fn opencode_stale_cache_probe_failure_marks_attempted_without_persisting_sweep() {
    let (hub, _em, _rx) = test_emitter();
    hub.settings.write().unwrap().tools.insert(
        "opencode".into(),
        yi_proto::ToolOverride {
            command: "/nonexistent-opencode-binary-for-test".into(),
            ..Default::default()
        },
    );
    let cached = vec![ModelOption {
        id: "google-ai-plan/gemini-4-hydrogen".into(),
        name: "Hydrogen".into(),
        description: String::new(),
        resolved: String::new(),
        efforts: vec![],
        default_effort: String::new(),
    }];
    hub.remember_models_for(ToolKind::Opencode, None, &cached);
    assert!(hub.needs_models_probe(ToolKind::Opencode, None));

    // Concurrent calls share the single-flight lock, fall back to cached models, mark attempted for this run,
    // and leave the persistent `opencode_efforts_swept` flag unset so a future restart or refresh retries.
    let opencode_id = AgentId::builtin("opencode");
    let (a, b) = tokio::join!(
        hub.probe_agent_models_once(&opencode_id, None, true),
        hub.probe_agent_models_once(&opencode_id, None, true),
    );
    assert_eq!(a.unwrap(), cached);
    assert_eq!(b.unwrap(), cached);
    assert!(!hub.needs_models_probe(ToolKind::Opencode, None));
    assert_eq!(hub.store.meta_get(crate::agents::opencode::META_EFFORTS_SWEPT).unwrap(), None);
}

#[test]
fn session_id_path_guard() {
    assert!(safe_sid(&uuid::Uuid::new_v4().to_string()));
    for bad in ["", "..", "../../victim", "/home/me", "a/b", r"C:\x", "abc def"] {
        assert!(!safe_sid(bad), "{bad}");
    }
}

/// Insert a session with a "running process" into the hub; returns a receiver showing which commands it gets
#[test]
fn model_lists_are_kept_per_account() {
    let tmp = tempfile::tempdir().unwrap();
    let (base, home) = (tmp.path().join("yi-base"), tmp.path().join("home"));
    std::fs::create_dir_all(&base).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let accounts = Arc::new(crate::accounts::test_manager(base, home));
    let hub = Hub::with_accounts(crate::store::Store::open_memory().unwrap(), Default::default(), accounts.clone());
    let opt = |id: &str| ModelOption { id: id.into(), name: id.into(), description: String::new(), resolved: String::new(),
        efforts: vec![], default_effort: String::new() };
    // A list saved before lists were per account (or by the system login) is what accounts start from
    hub.remember_models_for(ToolKind::Claude, None, &[opt("legacy")]);
    let key = |label: &str| accounts.save(crate::accounts::SaveAccountRequest {
        agent: AgentId::builtin("claude"), id: None, label: Some(label.into()), auth_kind: Some(AccountAuthKind::ApiKey),
        allow_auto_failover: None, priority: None,
        api_config: Some(ApiKeyConfig { api_key: format!("sk-ant-{label}"), ..Default::default() }),
        verified_identity: None, activate: false,
    }).unwrap();
    let (a, b) = (key("a"), key("b"));
    assert_eq!(hub.cached_models(ToolKind::Claude, Some(&a.id))[0].id, "legacy");
    assert!(!hub.has_saved_models(ToolKind::Claude, Some(&a.id)));
    hub.remember_models_for(ToolKind::Claude, Some(&a.id), &[opt("only-a")]);
    assert_eq!(hub.cached_models(ToolKind::Claude, Some(&a.id))[0].id, "only-a");
    assert_eq!(hub.cached_models(ToolKind::Claude, Some(&b.id))[0].id, "legacy");

    // A running session on account B keeps its list when account A is refreshed
    let _rx = live(&hub, "on-b", SessionMode::Structured, SessionStatus::Running, 0);
    {
        let rt = hub.get("on-b").unwrap();
        rt.info.lock().unwrap().tool = ToolKind::Claude;
        rt.info.lock().unwrap().account_id = Some(b.id.clone());
        rt.proc.lock().unwrap().models = SessionModels { account: Some(b.id.clone()), list: vec![opt("b-start")] };
    }
    hub.apply_refreshed_models(ToolKind::Claude, Some(&a.id), &[opt("only-a"), opt("a-new")]);
    assert_eq!(hub.cached_models(ToolKind::Claude, Some(&a.id)).len(), 2);
    let on_b: Vec<_> = hub.models_for(&hub.get("on-b").unwrap()).into_iter().map(|m| m.id).collect();
    assert_eq!(on_b, ["b-start"]);
    hub.apply_refreshed_models(ToolKind::Claude, Some(&b.id), &[opt("b-new")]);
    let on_b: Vec<_> = hub.models_for(&hub.get("on-b").unwrap()).into_iter().map(|m| m.id).collect();
    assert_eq!(on_b, ["b-new"]);
}

fn claude_key_hub() -> (Arc<Hub>, Arc<crate::accounts::AccountManager>, tempfile::TempDir) {
    let tmp = tempfile::tempdir().unwrap();
    let (base, home) = (tmp.path().join("yi-base"), tmp.path().join("home"));
    std::fs::create_dir_all(&base).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let accounts = Arc::new(crate::accounts::test_manager(base, home));
    let hub = Hub::with_accounts(Store::open_memory().unwrap(), Default::default(), accounts.clone());
    (hub, accounts, tmp)
}

fn claude_key(accounts: &crate::accounts::AccountManager, label: &str, activate: bool) -> String {
    accounts.save(crate::accounts::SaveAccountRequest {
        agent: AgentId::builtin("claude"), id: None, label: Some(label.into()), auth_kind: Some(AccountAuthKind::ApiKey),
        allow_auto_failover: None, priority: None,
        api_config: Some(ApiKeyConfig { api_key: format!("sk-ant-{label}"), ..Default::default() }),
        verified_identity: None, activate,
    }).unwrap().id
}

#[test]
fn a_session_drops_its_model_list_when_its_account_changes() {
    let (hub, accounts, _tmp) = claude_key_hub();
    let (a, b) = (claude_key(&accounts, "a", false), claude_key(&accounts, "b", false));
    let opt = |id: &str| ModelOption { id: id.into(), name: id.into(), description: String::new(), resolved: String::new(),
        efforts: vec![], default_effort: String::new() };
    let _rx = live(&hub, "s", SessionMode::Structured, SessionStatus::Running, 0);
    {
        let rt = hub.get("s").unwrap();
        rt.info.lock().unwrap().tool = ToolKind::Claude;
        rt.info.lock().unwrap().account_id = Some(a.clone());
        rt.proc.lock().unwrap().launched_account = Some(a.clone());
    }
    Emitter { hub: hub.clone(), sid: "s".into(), gen: 0 }.models(vec![opt("from-a")]);
    hub.remember_models_for(ToolKind::Claude, Some(&b), &[opt("from-b")]);
    let ids = || hub.models_for(&hub.get("s").unwrap()).into_iter().map(|m| m.id).collect::<Vec<_>>();
    assert_eq!(ids(), ["from-a"]);
    // Switched to account B (the process restarts later): B's list, not the old process's
    hub.get("s").unwrap().info.lock().unwrap().account_id = Some(b.clone());
    assert_eq!(ids(), ["from-b"]);
}

#[test]
fn a_system_login_process_saves_for_the_system_login_after_an_account_becomes_active() {
    let (hub, accounts, _tmp) = claude_key_hub();
    let opt = |id: &str| ModelOption { id: id.into(), name: id.into(), description: String::new(), resolved: String::new(),
        efforts: vec![], default_effort: String::new() };
    let _rx = live(&hub, "s", SessionMode::Structured, SessionStatus::Running, 0);
    hub.get("s").unwrap().info.lock().unwrap().tool = ToolKind::Claude;
    // Launched with no account (launched_account None); the first account is made active before it reports
    let a = claude_key(&accounts, "a", true);
    Emitter { hub: hub.clone(), sid: "s".into(), gen: 0 }.models(vec![opt("system")]);
    assert_eq!(hub.saved_models(ToolKind::Claude, None).unwrap()[0].id, "system");
    assert!(hub.saved_models(ToolKind::Claude, Some(&a)).is_none());
}

#[test]
fn a_cut_short_cursor_list_never_replaces_a_full_one() {
    let (hub, _em, _rx) = test_emitter();
    let opt = |id: String| ModelOption { id: id.clone(), name: id, description: String::new(), resolved: String::new(),
        efforts: vec![], default_effort: String::new() };
    let full: Vec<_> = (0..12).map(|i| opt(format!("m{i}"))).collect();
    assert!(hub.remember_models_for(ToolKind::Cursor, Some("acc"), &full));
    assert!(!hub.remember_models_for(ToolKind::Cursor, Some("acc"), &[opt("auto".into())]));
    let tiny4: Vec<_> = (0..4).map(|i| opt(format!("t{i}"))).collect();
    assert!(!hub.remember_models_for(ToolKind::Cursor, Some("acc"), &tiny4));
    assert!(hub.remember_models_for(ToolKind::Cursor, Some("acc"), &full), "the same list again counts as saved");
    assert_eq!(hub.saved_models(ToolKind::Cursor, Some("acc")).unwrap().len(), 12);

    // A legitimate catalog/plan reduction still > 4 models must be accepted rather than rejected forever.
    let shrunk: Vec<_> = (0..5).map(|i| opt(format!("s{i}"))).collect();
    assert!(hub.remember_models_for(ToolKind::Cursor, Some("acc"), &shrunk));
    assert_eq!(hub.saved_models(ToolKind::Cursor, Some("acc")).unwrap().len(), 5);
}

#[test]
fn a_refresh_also_checks_the_thinking_level_of_sessions_reading_the_saved_list() {
    let (hub, _em, mut rx) = test_emitter();
    test_set_tool(&hub, "s", ToolKind::Codex);
    let opt = |id: &str, efforts: &[&str]| ModelOption { id: id.into(), name: id.into(), description: String::new(),
        resolved: String::new(), efforts: efforts.iter().map(|e| e.to_string()).collect(), default_effort: String::new() };
    {
        let rt = hub.get("s").unwrap();
        let mut i = rt.info.lock().unwrap();
        i.model = Some("gpt".into());
        i.effort = Some("high".into());
    }
    hub.apply_refreshed_models(ToolKind::Codex, None, &[opt("gpt", &["low"])]);
    assert_eq!(hub.get("s").unwrap().info.lock().unwrap().effort, None);
    assert!(std::iter::from_fn(|| rx.try_recv().ok()).any(|c| matches!(c, AdapterCmd::SetEffort(ref e) if e.is_empty())));
}

#[tokio::test]
async fn an_inactive_system_wide_account_is_not_probed_for_models() {
    let tmp = tempfile::tempdir().unwrap();
    let (base, home) = (tmp.path().join("yi-base"), tmp.path().join("home"));
    std::fs::create_dir_all(&base).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let accounts = Arc::new(crate::accounts::test_manager(base, home));
    let hub = Hub::with_accounts(Store::open_memory().unwrap(), Default::default(), accounts.clone());
    let snap = |token: &str| crate::accounts::SnapshotBundle {
        files: [(".gemini/antigravity-cli/antigravity-oauth-token".into(), token.into())].into_iter().collect(),
        ..Default::default()
    };
    let _a = accounts.save_oauth_from_dir(&AgentId::builtin("antigravity"), None, Some("Google A"), None, Some(snap("eyJ0b2tlbiI6ImEifQ==")), true).unwrap();
    let b = accounts.save_oauth_from_dir(&AgentId::builtin("antigravity"), None, Some("Google B"), None, Some(snap("eyJ0b2tlbiI6ImIifQ==")), false).unwrap();
    let agy = hub
        .agents
        .builtin(&AgentId::builtin("antigravity"))
        .unwrap()
        .clone();
    let err = agy
        .probe()
        .unwrap()
        .probe_models(&hub, &Default::default(), Some(&b.id))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("host-active account"), "{err}");
}

#[test]
fn an_old_process_reports_models_for_the_account_it_started_on() {
    let tmp = tempfile::tempdir().unwrap();
    let (base, home) = (tmp.path().join("yi-base"), tmp.path().join("home"));
    std::fs::create_dir_all(&base).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let accounts = Arc::new(crate::accounts::test_manager(base, home));
    let hub = Hub::with_accounts(Store::open_memory().unwrap(), Default::default(), accounts.clone());
    let key = |label: &str| accounts.save(crate::accounts::SaveAccountRequest {
        agent: AgentId::builtin("claude"), id: None, label: Some(label.into()), auth_kind: Some(AccountAuthKind::ApiKey),
        allow_auto_failover: None, priority: None,
        api_config: Some(ApiKeyConfig { api_key: format!("sk-ant-{label}"), ..Default::default() }),
        verified_identity: None, activate: false,
    }).unwrap();
    let (a, b) = (key("a"), key("b"));
    let opt = |id: &str| ModelOption { id: id.into(), name: id.into(), description: String::new(), resolved: String::new(),
        efforts: vec![], default_effort: String::new() };
    let _rx = live(&hub, "s", SessionMode::Structured, SessionStatus::Running, 0);
    {
        let rt = hub.get("s").unwrap();
        rt.info.lock().unwrap().tool = ToolKind::Claude;
        rt.proc.lock().unwrap().launched_account = Some(a.id.clone());
        // Switched to B while A's process finishes its turn
        rt.info.lock().unwrap().account_id = Some(b.id.clone());
    }
    let em = Emitter { hub: hub.clone(), sid: "s".into(), gen: 0 };
    em.models(vec![opt("from-a")]);
    assert_eq!(hub.saved_models(ToolKind::Claude, Some(&a.id)).unwrap()[0].id, "from-a");
    assert!(hub.saved_models(ToolKind::Claude, Some(&b.id)).is_none());
    assert!(hub.models_for(&hub.get("s").unwrap()).is_empty());
}

#[test]
fn an_accounts_first_cursor_list_is_saved_even_when_the_system_list_is_longer() {
    let (hub, _em, _rx) = test_emitter();
    let opt = |id: String| ModelOption { id: id.clone(), name: id, description: String::new(), resolved: String::new(),
        efforts: vec![], default_effort: String::new() };
    hub.remember_models_for(ToolKind::Cursor, None, &(0..30).map(|i| opt(format!("m{i}"))).collect::<Vec<_>>());
    hub.remember_models_for(ToolKind::Cursor, Some("acc"), &(0..10).map(|i| opt(format!("m{i}"))).collect::<Vec<_>>());
    assert_eq!(hub.saved_models(ToolKind::Cursor, Some("acc")).unwrap().len(), 10);
    // Now that the account has its own list, a cut-short one is still ignored
    hub.remember_models_for(ToolKind::Cursor, Some("acc"), &[opt("auto".into())]);
    assert_eq!(hub.saved_models(ToolKind::Cursor, Some("acc")).unwrap().len(), 10);
}

pub(super) fn live(hub: &Hub, id: &str, mode: SessionMode, status: SessionStatus, updated_at: i64) -> mpsc::UnboundedReceiver<AdapterCmd> {
    let info = SessionInfo {
        id: id.into(),
        agent: None,
        tool: ToolKind::Kiro,
        mode,
        cwd: "/tmp".into(),
        title: String::new(),
        title_auto: false,
        status,
        external_id: Some(format!("ext-{id}")),
        created_at: 0,
        updated_at,
        last_process_error_at: None,
        last_seq: 0,
        pending_permissions: 0,
        usage: Default::default(),
        model: None,
        command: None,
        context_percent: None,
        permission_mode: None,
        effort: None,
        model_config_options: vec![],
        model_config_pending: false,
        pinned: false,
        queued: vec![],
        queue_paused: None,
        restart_interrupted: false,
        background_tasks: vec![],
        parent_id: None,
        workspace_dir: None,
        side_chat: false,
        synced_users: None,
        auto_resume: None,
        auto_resume_paused: None,
        limit_hits: 0,
        computer_use: false,
        browser_use: false,
        browser_profile_id: None,
        pending: None,
        turn: None,
        bot: None,
        client_mcp: vec![],
        append_system_prompt: None,
        account_id: None,
        account_label: None,
        checkpoints: vec![],
        review: None,
        collab: None,
        worktree: None,
        browser: None,
        acp_agent_id: None,
        acp_agent_name: None,
        ai_dispatched: false,
        user_taken_over: false,
        active_schedule_count: 0,
        schedule_count: Some(0),
    };
    let rt = new_rt(info);
    let (tx, rx) = mpsc::unbounded_channel();
    rt.proc.lock().unwrap().cmd = Some(tx);
    hub.sessions.lock().unwrap().insert(id.into(), Arc::new(rt));
    rx
}

#[test]
fn resume_decisions() {
    let now = 1_000_000_000;
    assert_eq!(resume_decision(true, now + 5000, 1, MAX_AUTO_RESUMES, now), Ok(now + 5000 + AUTO_RESUME_DELAY_MS));
    // Reset time already passed: continue shortly
    assert_eq!(resume_decision(true, now - 5000, 1, MAX_AUTO_RESUMES, now), Ok(now + AUTO_RESUME_DELAY_MS));
    assert_eq!(resume_decision(false, now + 5000, 1, MAX_AUTO_RESUMES, now), Err("off"));
    assert_eq!(resume_decision(true, now + AUTO_RESUME_HORIZON_MS + 1, MAX_AUTO_RESUMES + 1, MAX_AUTO_RESUMES, now), Err("far"));
    assert_eq!(resume_decision(true, now + 5000, MAX_AUTO_RESUMES + 1, MAX_AUTO_RESUMES, now), Err("repeated"));
    // 0 means unlimited consecutive hits
    assert_eq!(resume_decision(true, now + 5000, MAX_AUTO_RESUMES + 50, 0, now), Ok(now + 5000 + AUTO_RESUME_DELAY_MS));
}

#[test]
fn exhausted_window_from_quota() {
    // tools.quota shapes: Codex resetsAt in ms, Claude as an ISO string
    let q = json!({"windows":[{"usedPercent":100,"resetsAt":2000},{"usedPercent":40,"resetsAt":9000}]});
    assert_eq!(exhausted_reset(&q, 1000), Some(2000));
    let q = json!({"windows":[{"usedPercent":100.0,"resetsAt":"2026-10-28T05:29:59Z"}]});
    assert_eq!(exhausted_reset(&q, 0), crate::util::parse_iso("2026-10-28T05:29:59Z"));
    assert_eq!(exhausted_reset(&q, i64::MAX), None);
    assert_eq!(exhausted_reset(&json!({"windows":[{"usedPercent":99,"resetsAt":5}]}), 0), None);
}

fn queue_texts(hub: &Hub, id: &str) -> Vec<String> {
    hub.info(id).unwrap().queued.into_iter().map(|q| q.text).collect()
}

#[tokio::test]
async fn queue_kept_across_restart_and_held() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("t.db");
    {
        let hub = Hub::new(crate::store::Store::open(&db).unwrap(), DaemonSettings::default());
        let _rx = live(&hub, "s", SessionMode::Structured, SessionStatus::Running, 0);
        hub.get("s").unwrap().info.lock().unwrap().tool = ToolKind::Cursor;
        hub.store.save_session(&hub.info("s").unwrap()).unwrap();
        hub.send("s", "one", vec![], true, None).unwrap();
        hub.send("s", "two", vec![], true, None).unwrap();
        assert_eq!(queue_texts(&hub, "s"), ["one", "two"]);
        assert_eq!(hub.info("s").unwrap().queue_paused, None);
    }
    let hub = Hub::new(crate::store::Store::open(&db).unwrap(), DaemonSettings::default());
    let info = hub.info("s").unwrap();
    assert_eq!(queue_texts(&hub, "s"), ["one", "two"]);
    assert_eq!(info.queue_paused.as_deref(), Some("restart"));
    assert_eq!(info.status, SessionStatus::Exited);
    // It was mid-turn: flagged, with a line in the timeline
    assert!(info.restart_interrupted);
    assert_eq!(info.updated_at, 0);
    let last = hub.store.events_since("s", 0, 1000).unwrap().pop().unwrap().body;
    assert!(matches!(last, EventBody::Interrupted { reason } if reason == "restart"));
    // Resume first asks the tool to finish the cut-off turn; the queue follows that turn
    let (tx, mut rx) = mpsc::unbounded_channel();
    hub.get("s").unwrap().proc.lock().unwrap().cmd = Some(tx);
    hub.queue_action("s", &json!({"action": "resume"})).unwrap();
    assert!(matches!(rx.try_recv(), Ok(AdapterCmd::Send(p)) if p.text == RESTART_CONTINUE_EN));
    let info = hub.info("s").unwrap();
    assert!(!info.restart_interrupted && info.queue_paused.is_none());
    assert_eq!(queue_texts(&hub, "s"), ["one", "two"]);
    hub.get("s").unwrap().proc.lock().unwrap().cmd = None;
    drop(rx);
    // A hold by hand keeps its reason across the next restart
    hub.queue_action("s", &json!({"action": "pause"})).unwrap();
    drop(hub);
    let hub = Hub::new(crate::store::Store::open(&db).unwrap(), DaemonSettings::default());
    assert_eq!(hub.info("s").unwrap().queue_paused.as_deref(), Some("user"));
    assert!(hub.interrupted_action("s", "dismiss").is_err(), "not cut off this time");
    // Clearing removes it from the store as well
    hub.queue_action("s", &json!({"action": "clear"})).unwrap();
    assert!(hub.info("s").unwrap().queue_paused.is_none());
    drop(hub);
    let hub = Hub::new(crate::store::Store::open(&db).unwrap(), DaemonSettings::default());
    assert!(queue_texts(&hub, "s").is_empty());
}

#[tokio::test]
async fn queue_edit_move_pause_resume() {
    let hub = Hub::new(
        crate::store::Store::open_memory().unwrap(),
        DaemonSettings { session_auto_rename: Some(false), ..Default::default() },
    );
    let mut rx = live(&hub, "s", SessionMode::Structured, SessionStatus::Running, 0);
    hub.get("s").unwrap().info.lock().unwrap().tool = ToolKind::Cursor;
    let em = Emitter { hub: hub.clone(), sid: "s".into(), gen: 0 };
    for t in ["a", "b", "c"] {
        hub.send("s", t, vec![], true, None).unwrap();
    }
    let ids: Vec<String> = hub.info("s").unwrap().queued.into_iter().map(|q| q.id).collect();
    hub.queue_action("s", &json!({"action": "edit", "id": ids[1], "text": "B"})).unwrap();
    hub.queue_action("s", &json!({"action": "move", "id": ids[2], "to": 0})).unwrap();
    assert_eq!(queue_texts(&hub, "s"), ["c", "a", "B"]);
    assert!(hub.queue_action("s", &json!({"action": "edit", "id": ids[0], "text": "  "})).is_err());
    assert!(hub.queue_action("s", &json!({"action": "edit", "id": "gone", "text": "x"})).is_err());

    // Held by hand: the turn end sends nothing
    hub.queue_action("s", &json!({"action": "pause"})).unwrap();
    assert_eq!(hub.info("s").unwrap().queue_paused.as_deref(), Some("user"));
    em.event(EventBody::TurnEnd { stop_reason: Some("end_turn".into()), model: None });
    em.status(SessionStatus::Idle, None);
    assert!(rx.try_recv().is_err(), "a held queue must wait");

    // Resuming an idle session sends the first one at once, the rest after each turn
    hub.queue_action("s", &json!({"action": "resume"})).unwrap();
    assert!(matches!(rx.try_recv(), Ok(AdapterCmd::Send(p)) if p.text == "c"));
    assert_eq!(queue_texts(&hub, "s"), ["a", "B"]);
    em.event(EventBody::TurnEnd { stop_reason: Some("end_turn".into()), model: None });
    assert!(matches!(rx.try_recv(), Ok(AdapterCmd::Send(p)) if p.text == "a"));

    // An interrupted turn holds the rest, and says why
    hub.interrupt("s").unwrap();
    assert!(matches!(rx.try_recv(), Ok(AdapterCmd::Interrupt)));
    em.event(EventBody::TurnEnd { stop_reason: Some("interrupted".into()), model: None });
    assert!(rx.try_recv().is_err());
    assert_eq!(hub.info("s").unwrap().queue_paused.as_deref(), Some("interrupt"));
    // The last message leaving the queue ends the hold
    hub.queue_action("s", &json!({"action": "remove", "id": hub.info("s").unwrap().queued[0].id})).unwrap();
    assert!(hub.info("s").unwrap().queue_paused.is_none());
}

#[tokio::test]
async fn hand_over_moves_queue_and_cancels_resume() {
    let hub = Hub::new(crate::store::Store::open_memory().unwrap(), DaemonSettings::default());
    let _ra = live(&hub, "a", SessionMode::Structured, SessionStatus::Running, 0);
    hub.get("a").unwrap().info.lock().unwrap().tool = ToolKind::Cursor;
    let _rb = live(&hub, "b", SessionMode::Structured, SessionStatus::Running, 0);
    let em = Emitter { hub: hub.clone(), sid: "a".into(), gen: 0 };
    hub.send("a", "next step", vec![], true, None).unwrap();
    em.event(crate::adapters::limit_hit(Some(now_ms() + 3_600_000), None));
    em.event(EventBody::TurnEnd { stop_reason: Some("error".into()), model: None });
    assert!(hub.info("a").unwrap().auto_resume.is_some());

    let to = hub.info("b").unwrap();
    hub.hand_over("a", &hub.get("a").unwrap(), &to);
    let a = hub.info("a").unwrap();
    assert!(a.auto_resume.is_none() && a.queued.is_empty());
    assert_eq!(limit_phases(&hub, "a").last().map(String::as_str), Some("cancelled:handoff"));
    assert_eq!(queue_texts(&hub, "b"), ["next step"]);
    assert_eq!(hub.info("b").unwrap().queue_paused.as_deref(), Some("handoff"));
    let last = hub.store.events_since("a", 0, 1000).unwrap().pop().unwrap().body;
    assert!(matches!(last, EventBody::Handoff(h) if h.session_id == "b" && h.to));
}

#[tokio::test]
async fn read_grants_follow_queued_messages_through_hand_over() {
    let hub = Hub::new(crate::store::Store::open_memory().unwrap(), DaemonSettings::default());
    let _ra = live(&hub, "a", SessionMode::Structured, SessionStatus::Running, 0);
    hub.get("a").unwrap().info.lock().unwrap().tool = ToolKind::Cursor;
    let _rb = live(&hub, "b", SessionMode::Structured, SessionStatus::Idle, 0);
    let _rt = live(&hub, "t", SessionMode::Structured, SessionStatus::Idle, 0);
    // Cursor mid-turn: the message is queued, and no grant exists until it is delivered
    hub.send_with_reads("a", "see the referenced session", vec![], true, None, vec!["t".into()]).unwrap();
    assert_eq!(queue_texts(&hub, "a"), ["see the referenced session"]);
    assert!(!hub.store.has_session_read("a", "t").unwrap());

    let to = hub.info("b").unwrap();
    hub.hand_over("a", &hub.get("a").unwrap(), &to);
    let item = hub.get("b").unwrap().queue.lock().unwrap().pop_front().unwrap();
    assert_eq!(item.reads, ["t"]);
    hub.send_queued("b", item).unwrap();
    // Granted to the session that delivered it, never to the original one
    assert!(hub.store.has_session_read("b", "t").unwrap());
    assert!(!hub.store.has_session_read("a", "t").unwrap());

    // Delivered at once when idle; a deleted target is skipped without failing the message
    hub.send_with_reads("t", "hello", vec![], true, None, vec!["gone".into()]).unwrap();
    assert!(!hub.store.has_session_read("t", "gone").unwrap());
}

#[tokio::test]
async fn mid_turn_steer_rules_across_tools() {
    use base64::Engine;
    let hub = Hub::new(
        crate::store::Store::open_memory().unwrap(),
        DaemonSettings { session_auto_rename: Some(false), ..Default::default() },
    );
    let png = IncomingImage {
        mime_type: "image/png".into(),
        data: base64::engine::general_purpose::STANDARD.encode(b"\x89PNG\r\n\x1a\n"),
    };

    // Antigravity, Qoder, CodeBuddy, Kiro steer directly while Running
    for (sid, tool) in [
        ("s-agy", ToolKind::Antigravity),
        ("s-qoder", ToolKind::Qoder),
        ("s-cb", ToolKind::Codebuddy),
        ("s-kiro", ToolKind::Kiro),
    ] {
        let mut rx = live(&hub, sid, SessionMode::Structured, SessionStatus::Running, 0);
        hub.get(sid).unwrap().info.lock().unwrap().tool = tool;
        hub.send(sid, "follow up now", vec![], true, None).unwrap();
        assert!(matches!(rx.try_recv(), Ok(AdapterCmd::Send(p)) if p.text == "follow up now"), "{tool:?} should steer while running");
        assert!(queue_texts(&hub, sid).is_empty(), "{tool:?} should not queue plain text while running");

        // Leading slash commands still queue on ACP tools
        hub.send(sid, "/compact", vec![], true, None).unwrap();
        assert!(rx.try_recv().is_err(), "{tool:?} slash command should queue");
        assert_eq!(queue_texts(&hub, sid), ["/compact"]);
        hub.queue_action(sid, &json!({"action": "clear"})).unwrap();

        // WaitingPermission queues on all ACP tools
        hub.get(sid).unwrap().info.lock().unwrap().status = SessionStatus::WaitingPermission;
        hub.send(sid, "wait for approval", vec![], true, None).unwrap();
        assert!(rx.try_recv().is_err(), "{tool:?} must queue while WaitingPermission");
        assert_eq!(queue_texts(&hub, sid), ["wait for approval"]);
        hub.queue_action(sid, &json!({"action": "clear"})).unwrap();
        hub.get(sid).unwrap().info.lock().unwrap().status = SessionStatus::Running;
    }

    // Kiro with image queues, while Antigravity/Qoder/CodeBuddy with image steer
    for (sid, tool, expect_steer) in [
        ("s-kiro-img", ToolKind::Kiro, false),
        ("s-cb-img", ToolKind::Codebuddy, true),
        ("s-agy-img", ToolKind::Antigravity, true),
        ("s-qoder-img", ToolKind::Qoder, true),
    ] {
        let mut rx = live(&hub, sid, SessionMode::Structured, SessionStatus::Running, 0);
        hub.get(sid).unwrap().info.lock().unwrap().tool = tool;
        hub.send(sid, "look at this", vec![png.clone()], true, None).unwrap();
        if expect_steer {
            assert!(matches!(rx.try_recv(), Ok(AdapterCmd::Send(p)) if p.images.len() == 1), "{tool:?} should steer with image");
            assert!(queue_texts(&hub, sid).is_empty());
        } else {
            assert!(rx.try_recv().is_err(), "{tool:?} with image must queue");
            assert_eq!(queue_texts(&hub, sid), ["look at this"]);
        }
    }

    // Cursor stays queued while Running
    let mut rx_cur = live(&hub, "s-cur", SessionMode::Structured, SessionStatus::Running, 0);
    hub.get("s-cur").unwrap().info.lock().unwrap().tool = ToolKind::Cursor;
    hub.send("s-cur", "wait turn end", vec![], true, None).unwrap();
    assert!(rx_cur.try_recv().is_err());
    assert_eq!(queue_texts(&hub, "s-cur"), ["wait turn end"]);

    // Claude / Codex keep steering during WaitingPermission
    for (sid, tool) in [("s-cl", ToolKind::Claude), ("s-cx", ToolKind::Codex)] {
        let mut rx = live(&hub, sid, SessionMode::Structured, SessionStatus::WaitingPermission, 0);
        hub.get(sid).unwrap().info.lock().unwrap().tool = tool;
        hub.send(sid, "still steer", vec![], true, None).unwrap();
        assert!(matches!(rx.try_recv(), Ok(AdapterCmd::Send(p)) if p.text == "still steer"), "{tool:?} should keep steering");
    }
}

fn limit_phases(hub: &Hub, id: &str) -> Vec<String> {
    hub.store
        .events_since(id, 0, 1000)
        .unwrap()
        .into_iter()
        .filter_map(|e| match e.body {
            EventBody::RateLimit { phase, reason, .. } => Some(format!("{phase}{}", reason.map(|r| format!(":{r}")).unwrap_or_default())),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn auto_resume_flow() {
    let hub = Hub::new(
        crate::store::Store::open_memory().unwrap(),
        DaemonSettings { session_auto_rename: Some(false), ..Default::default() },
    );
    let mut rx = live(&hub, "s", SessionMode::Structured, SessionStatus::Running, 0);
    let em = Emitter { hub: hub.clone(), sid: "s".into(), gen: 0 };
    hub.get("s").unwrap().queue.lock().unwrap().push_back(Queued { id: "q".into(), text: "later".into(), images: vec![], now: false, origin: None, reads: vec![], human_takeover: false, schedule_id: None });

    // The turn fails on the limit: scheduled, the queue is held
    let resets = now_ms() + 3_600_000;
    em.event(crate::adapters::limit_hit(Some(resets), Some("five_hour".into())));
    em.event(EventBody::TurnEnd { stop_reason: Some("error".into()), model: None });
    let info = hub.info("s").unwrap();
    assert_eq!(info.auto_resume.as_ref().map(|a| a.at), Some(resets + AUTO_RESUME_DELAY_MS));
    assert_eq!(info.limit_hits, 1);
    assert!(rx.try_recv().is_err(), "queued message must wait");
    assert_eq!(limit_phases(&hub, "s"), ["hit", "scheduled"]);

    // The user sends a message by hand: cancelled
    hub.send("s", "hi", vec![], false, None).unwrap();
    assert!(hub.info("s").unwrap().auto_resume.is_none());
    assert!(matches!(rx.try_recv(), Ok(AdapterCmd::Send(p)) if p.text == "hi"));
    assert_eq!(limit_phases(&hub, "s"), ["hit", "scheduled", "cancelled:manual"]);

    // Hit again, then "Continue now" sends the continue message (English: no CJK in the title, no language reported)
    em.event(crate::adapters::limit_hit(Some(resets), None));
    em.event(EventBody::TurnEnd { stop_reason: Some("error".into()), model: None });
    assert_eq!(hub.info("s").unwrap().limit_hits, 2);
    hub.auto_resume_action("s", "now").unwrap();
    assert!(matches!(rx.try_recv(), Ok(AdapterCmd::Send(p)) if p.text == CONTINUE_EN));
    assert!(hub.auto_resume_action("s", "cancel").is_err());

    // A normal turn end resets the counter and releases the queue
    em.event(EventBody::TurnEnd { stop_reason: Some("end_turn".into()), model: None });
    assert_eq!(hub.info("s").unwrap().limit_hits, 0);
    assert!(matches!(rx.try_recv(), Ok(AdapterCmd::Send(p)) if p.text == "later"));

    // Language follows the client; past MAX_AUTO_RESUMES it gives up
    hub.settings.write().unwrap().ui_lang = Some("zh".into());
    assert_eq!(hub.continue_text(&hub.info("s").unwrap()), CONTINUE_ZH);
    for _ in 0..=MAX_AUTO_RESUMES {
        em.event(crate::adapters::limit_hit(Some(resets), None));
        em.event(EventBody::TurnEnd { stop_reason: Some("error".into()), model: None });
        hub.cancel_resume("s", "user");
    }
    assert!(limit_phases(&hub, "s").last().unwrap() == "skipped:repeated");
}

#[test]
fn cursor_cache_rechecks_no_parameters_and_old_model_strings_split() {
    let (hub, em, _rx) = test_emitter();
    let opt = |id: &str, values: &[&str]| ModelConfigOption {
        id: id.into(), name: id.into(), category: if id == "reasoning" { "thought_level" } else { "model_config" }.into(),
        description: String::new(), current_value: String::new(),
        options: values.iter().map(|v| yi_proto::ModelConfigValue { value: (*v).into(), name: (*v).into() }).collect(),
    };
    // "No parameters" left by an earlier daemon is asked again before it counts
    let cursor_id = AgentId::builtin("cursor");
    hub.store.save_model_config("grok-4.7", &[]).unwrap();
    assert!(hub.cached_config_for(&cursor_id, "grok-4.7").is_none());
    hub.save_config_for(&cursor_id, "composer-2.5", &[]);
    assert_eq!(hub.cached_config_for(&cursor_id, "composer-2.5"), Some(vec![]));
    // A session on an old `model[k=v,…]` string keeps just the model once Cursor answers; the string's values are kept
    {
        let rt = hub.get("s").unwrap();
        let mut i = rt.info.lock().unwrap();
        i.tool = ToolKind::Cursor;
        i.model = Some("grok-4.7[context=256k,reasoning_effort=high,fast=true]".into());
    }
    em.model_config_confirmed("grok-4.7", vec![opt("fast", &["false", "true"]), opt("reasoning", &["low", "high"]), opt("context", &["256k", "500k"])]);
    let i = hub.info("s").unwrap();
    assert_eq!(i.model.as_deref(), Some("grok-4.7"));
    assert_eq!(i.model_config_options.iter().map(|o| o.current_value.as_str()).collect::<Vec<_>>(), ["true", "high", "256k"]);
    assert_eq!(hub.cached_config_for(&cursor_id, "grok-4.7").unwrap().len(), 3);
}

#[tokio::test]
async fn files_session_has_no_process() {
    let hub = Hub::new(crate::store::Store::open_memory().unwrap(), DaemonSettings::default());
    let dir = tempfile::tempdir().unwrap();
    let p = CreateParams {
        tool: "files".into(),
        cwd: dir.path().display().to_string(),
        prompt: Some("hi".into()),
        resume_id: Some("x".into()),
        ..Default::default()
    };
    let info = hub.create(p.clone()).unwrap();
    assert_eq!(info.tool, ToolKind::Files);
    assert_eq!(info.status, SessionStatus::Idle);
    assert!(info.external_id.is_none());
    let rt = hub.get(&info.id).unwrap();
    assert!(hub.running_tx(&rt).is_none());
    assert_eq!(hub.store.max_seq(&info.id).unwrap(), 0, "prompt must not be sent");
    // Several in the same directory
    assert_ne!(hub.create(p).unwrap().id, info.id);
    // Process actions are refused or no-ops
    assert!(hub.send(&info.id, "x", vec![], false, None).is_err());
    assert!(hub.set_mode(&info.id, SessionMode::Terminal).await.is_err());
    assert!(hub.clear(&info.id).await.is_err());
    hub.resume(&info.id, 80, 24).unwrap();
    assert!(hub.running_tx(&rt).is_none());
    assert_eq!(hub.info(&info.id).unwrap().status, SessionStatus::Idle);
    hub.delete(&info.id).unwrap();
    assert!(hub.info(&info.id).is_err());
}

fn killed(rx: &mut mpsc::UnboundedReceiver<AdapterCmd>) -> bool {
    matches!(rx.try_recv(), Ok(AdapterCmd::Kill))
}

#[test]
fn make_room_stops_least_recently_used_idle() {
    use SessionMode::*;
    use SessionStatus::*;
    let settings = DaemonSettings { max_live_processes: Some(3), ..Default::default() };
    let hub = Hub::new(crate::store::Store::open_memory().unwrap(), settings);
    let mut old = live(&hub, "old", Structured, Idle, 1);
    let mut newer = live(&hub, "newer", Structured, Idle, 5);
    let mut busy = live(&hub, "busy", Structured, Running, 0);
    let mut asking = live(&hub, "asking", Structured, WaitingPermission, 0);
    let mut term = live(&hub, "term", Terminal, Idle, 0);
    // 4 open in chat mode, and opening 1 more must bring it down to 2: both idle ones must stop; busy, awaiting-approval and terminal ones are left alone
    hub.make_room("new");
    assert!(killed(&mut old) && killed(&mut newer));
    assert!(!killed(&mut busy) && !killed(&mut asking) && !killed(&mut term));

    // When only 1 over, stop only the least recently used one
    let hub = Hub::new(
        crate::store::Store::open_memory().unwrap(),
        DaemonSettings { max_live_processes: Some(3), ..Default::default() },
    );
    let mut a = live(&hub, "a", Structured, Idle, 1);
    let mut b = live(&hub, "b", Structured, Idle, 2);
    let mut c = live(&hub, "c", Structured, Idle, 3);
    hub.make_room("new");
    assert!(killed(&mut a) && !killed(&mut b) && !killed(&mut c));
    // Restarting the process of an already open session doesn't count as a new one
    let mut c2 = live(&hub, "c", Structured, Idle, 3);
    hub.make_room("c");
    assert!(!killed(&mut c2));

    // 0 means unlimited
    let hub = Hub::new(
        crate::store::Store::open_memory().unwrap(),
        DaemonSettings { max_live_processes: Some(0), ..Default::default() },
    );
    let mut rxs: Vec<_> = (0..10).map(|i| live(&hub, &format!("s{i}"), Structured, Idle, i)).collect();
    hub.make_room("new");
    assert!(rxs.iter_mut().all(|r| !killed(r)));
}

#[test]
fn release_idle_covers_waiting_and_error() {
    use SessionMode::*;
    use SessionStatus::*;
    let hub = Hub::new(crate::store::Store::open_memory().unwrap(), Default::default());
    let long_ago = crate::util::now_ms() - 31 * 60_000;
    let mut idle = live(&hub, "idle", Structured, Idle, long_ago);
    let mut asking = live(&hub, "asking", Structured, WaitingPermission, long_ago);
    let mut err = live(&hub, "err", Structured, Error, long_ago);
    let mut busy = live(&hub, "busy", Structured, Running, long_ago);
    let mut term = live(&hub, "term", Terminal, Idle, long_ago);
    let mut recent = live(&hub, "recent", Structured, Idle, crate::util::now_ms());
    let mut queued = live(&hub, "queued", Structured, Idle, long_ago);
    hub.get("queued").unwrap().queue.lock().unwrap().push_back(Queued {
        id: "q".into(),
        text: "x".into(),
        images: vec![],
        now: false,
        origin: None,
        reads: vec![],
        human_takeover: false,
        schedule_id: None,
    });
    hub.release_idle();
    assert!(killed(&mut idle) && killed(&mut asking) && killed(&mut err));
    assert!(!killed(&mut busy) && !killed(&mut term) && !killed(&mut recent) && !killed(&mut queued));
}

#[test]
fn tool_in_use_counts_busy_and_releases_idle() {
    use SessionMode::*;
    use SessionStatus::*;
    let hub = Hub::new(crate::store::Store::open_memory().unwrap(), Default::default());
    let now = crate::util::now_ms();
    let mut idle = live(&hub, "idle", Structured, Idle, now);
    let mut busy = live(&hub, "busy", Structured, Running, now);
    let mut term = live(&hub, "term", Terminal, Idle, now);
    // Another tool's session is never touched
    let mut other = live(&hub, "other", Structured, Idle, now);
    hub.get("other").unwrap().info.lock().unwrap().tool = ToolKind::Claude;
    let (n, released) = hub.tool_in_use(ToolKind::Kiro, false);
    assert_eq!((n, released.len()), (if cfg!(windows) { 2 } else { 1 }, 0));
    assert!(!killed(&mut idle));
    let (n, released) = hub.tool_in_use(ToolKind::Kiro, true);
    assert_eq!((n, released.len()), (if cfg!(windows) { 2 } else { 1 }, 1));
    assert!(killed(&mut idle) && !killed(&mut busy) && !killed(&mut term) && !killed(&mut other));
}

#[test]
fn delete_unknown_session_is_rejected() {
    let hub = Hub::new(crate::store::Store::open_memory().unwrap(), Default::default());
    assert!(hub.delete("../../victim").is_err());
    assert!(hub.delete("").is_err());
}

#[test]
fn delete_and_gateways_never_remove_outside_or_unregistered_tickets() {
    let tmp = tempfile::tempdir().unwrap();
    let victim = tmp.path().join("victim.json");
    std::fs::write(&victim, r#"{"keep":true}"#).unwrap();

    let sess_dir = tmp.path().join("session-tickets");
    let rev_dir = tmp.path().join("review-tickets");
    let mem_dir = tmp.path().join("memory");
    std::fs::create_dir_all(&sess_dir).unwrap();
    std::fs::create_dir_all(&rev_dir).unwrap();
    std::fs::create_dir_all(mem_dir.join("tickets")).unwrap();

    let smcp = crate::session_mcp::SessionMcp::new(sess_dir.clone());
    let rmcp = crate::review_mcp::ReviewMcp::new(rev_dir.clone());
    let mem = crate::memory::Memories::new(crate::memory::store::MemoryStore::new(Some(mem_dir)));

    for bad_id in ["../victim", "../../victim", "sub/victim", "sub\\victim", ""] {
        assert!(smcp.ensure_session(bad_id).is_err());
        assert!(rmcp.ensure_session(bad_id).is_err());
        assert!(mem.ensure_session(bad_id, tmp.path(), false).is_err());
        smcp.remove_session(bad_id);
        rmcp.remove_session(bad_id);
        mem.remove_session(bad_id);
        assert!(victim.exists(), "traversal id {bad_id:?} must not remove outside file");
    }

    // Even a valid-looking ID that was never registered must not delete an unregistered file.
    let orphan_sess = sess_dir.join("orphan.json");
    let orphan_rev = rev_dir.join("orphan.json");
    std::fs::write(&orphan_sess, r#"{"orphan":true}"#).unwrap();
    std::fs::write(&orphan_rev, r#"{"orphan":true}"#).unwrap();
    smcp.remove_session("orphan");
    rmcp.remove_session("orphan");
    assert!(orphan_sess.exists());
    assert!(orphan_rev.exists());

    // Hub::kill and Hub::delete reject unknown/traversal IDs before touching any gateway tickets.
    let hub = Hub::new(crate::store::Store::open_memory().unwrap(), Default::default());
    assert!(hub.kill("../victim").is_err());
    assert!(hub.delete("../victim").is_err());
    assert!(victim.exists());
}

#[test]
fn create_rejects_computer_use_for_non_chat_tools() {
    let dir = tempfile::tempdir().unwrap();
    let hub = Hub::new(crate::store::Store::open_memory().unwrap(), Default::default());
    let cwd = dir.path().display().to_string();
    for (tool, mode) in [("shell", None), ("files", None), ("claude", Some(SessionMode::Terminal))] {
        let err = hub
            .create(CreateParams {
                tool: tool.into(),
                cwd: cwd.clone(),
                mode,
                computer_use: true,
                ..Default::default()
            })
            .unwrap_err();
        assert!(err.to_string().contains("Computer Use is only supported in AI chat mode"), "{err}");
    }
}

#[tokio::test]
async fn switch_account_keeps_same_session_and_prepares_handoff() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().join("yi-base");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&base).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let accounts = Arc::new(crate::accounts::test_manager(base, home.clone()));
    let hub = Hub::with_accounts(crate::store::Store::open_memory().unwrap(), Default::default(), accounts.clone());

    // Codex (Isolated): two OAuth accounts; switching preserves external_id & copies rollout jsonl
    let dir_a = tmp.path().join("codex-a");
    std::fs::create_dir_all(&dir_a).unwrap();
    std::fs::write(&dir_a.join("auth.json"), r#"{"tokens":{"access_token":"tok-a"}}"#).unwrap();
    let acc_a = accounts.save_oauth_from_dir(&AgentId::builtin("codex"), None, Some("Codex A"), Some(&dir_a), None, true).unwrap();

    let dir_b = tmp.path().join("codex-b");
    std::fs::create_dir_all(&dir_b).unwrap();
    std::fs::write(&dir_b.join("auth.json"), r#"{"tokens":{"access_token":"tok-b"}}"#).unwrap();
    let acc_b = accounts.save_oauth_from_dir(&AgentId::builtin("codex"), None, Some("Codex B"), Some(&dir_b), None, false).unwrap();

    let mut rx_codex = live(&hub, "s-codex", SessionMode::Structured, SessionStatus::Idle, 0);
    {
        let rt = hub.get("s-codex").unwrap();
        let mut i = rt.info.lock().unwrap();
        i.tool = ToolKind::Codex;
        i.external_id = Some("thread-123".into());
        i.account_id = Some(acc_a.id.clone());
        i.account_label = Some(acc_a.label.clone());
    }
    let rollout_src = accounts.profile_home(&AgentId::builtin("codex"), &acc_a.id).join("sessions/2026/11/15/rollout-thread-123.jsonl");
    std::fs::create_dir_all(rollout_src.parent().unwrap()).unwrap();
    std::fs::write(&rollout_src, "{\"id\":\"thread-123\"}\n").unwrap();

    let updated = hub.switch_session_account("s-codex", &acc_b.id, Some("manual"), false).unwrap();
    assert_eq!(updated.id, "s-codex");
    assert_eq!(updated.account_id.as_deref(), Some(acc_b.id.as_str()));
    assert_eq!(updated.external_id.as_deref(), Some("thread-123"));
    assert!(accounts.profile_home(&AgentId::builtin("codex"), &acc_b.id).join("sessions/2026/11/15/rollout-thread-123.jsonl").exists());
    assert!(matches!(rx_codex.try_recv(), Ok(AdapterCmd::Kill)));
    let evs = hub.backlog("s-codex", 0).unwrap();
    assert!(evs.iter().any(|e| matches!(&e.body, EventBody::AccountSwitched { context_carried, to_label, .. } if context_carried == "native_resume" && to_label == "Codex B")));

    // HostActive OAuth -> Isolated API Key on Antigravity: clears external_id, injects handoff cleanly without polluting UserMessage
    let agy_snap_a = crate::accounts::SnapshotBundle {
        files: [(".gemini/antigravity-cli/antigravity-oauth-token".into(), "{\"token\":\"t1\"}".into())].into_iter().collect(),
        ..Default::default()
    };
    let agy_oauth = accounts.save_oauth_from_dir(&AgentId::builtin("antigravity"), None, Some("Google A"), None, Some(agy_snap_a), true).unwrap();
    let agy_key = accounts.save(crate::accounts::SaveAccountRequest { agent: AgentId::builtin("antigravity"),
id: None,
        label: Some("Gemini Key".into()),
        auth_kind: Some(AccountAuthKind::ApiKey),
        allow_auto_failover: None,
        priority: None,
        api_config: Some(ApiKeyConfig { api_key: "AIzaTestKey".into(), ..Default::default() }),
        verified_identity: None,
        activate: false,
    }).unwrap();
    assert!(!agy_key.allow_auto_failover);

    let mut rx_agy = live(&hub, "s-agy", SessionMode::Structured, SessionStatus::Idle, 0);
    {
        let rt = hub.get("s-agy").unwrap();
        let mut i = rt.info.lock().unwrap();
        i.tool = ToolKind::Antigravity;
        i.external_id = Some("conv-old".into());
        i.account_id = Some(agy_oauth.id.clone());
        i.account_label = Some(agy_oauth.label.clone());
    }
    hub.emit("s-agy", 0, EventBody::UserMessage { text: "fix login bug".into(), images: vec![], origin: None });
    hub.emit("s-agy", 0, EventBody::AssistantText { id: "a1".into(), text: "I inspected auth.rs and found the issue.".into() });
    hub.emit("s-agy", 0, EventBody::TurnEnd { stop_reason: Some("end_turn".into()), model: None });

    let updated_agy = hub.switch_session_account("s-agy", &agy_key.id, Some("manual"), false).unwrap();
    assert_eq!(updated_agy.external_id, None);
    assert_eq!(updated_agy.account_id.as_deref(), Some(agy_key.id.as_str()));
    assert!(matches!(rx_agy.try_recv(), Ok(AdapterCmd::Kill)));
    // Next prompt on the switched session (with a fresh running adapter channel attached for test)
    let (tx_new, mut rx_new) = mpsc::unbounded_channel();
    {
        let rt = hub.get("s-agy").unwrap();
        let resolved = accounts.resolve(&AgentId::builtin("antigravity"), Some(&agy_key.id));
        let expected = hub.session_launch_fingerprint(&hub.settings.read().unwrap(), &updated_agy, false, resolved.as_ref());
        rt.proc.lock().unwrap().mcp_fingerprint = expected;
        rt.proc.lock().unwrap().cmd = Some(tx_new);
    }
    hub.send("s-agy", "continue fixing auth.rs", vec![], false, None).unwrap();
    let sent_prompt = match rx_new.try_recv().unwrap() {
        AdapterCmd::Send(p) => p.text,
        other => panic!("expected Send prompt, got {other:?}"),
    };
    assert!(sent_prompt.contains("<yi-account-handoff>"), "{sent_prompt}");
    assert!(sent_prompt.contains("fix login bug"), "{sent_prompt}");
    assert!(sent_prompt.ends_with("continue fixing auth.rs"), "{sent_prompt}");
    let agy_evs = hub.backlog("s-agy", 0).unwrap();
    let last_user = agy_evs.iter().rev().find_map(|e| match &e.body {
        EventBody::UserMessage { text, .. } => Some(text.as_str()),
        _ => None,
    }).unwrap();
    assert_eq!(last_user, "continue fixing auth.rs");

    // Terminal-mode running session: switching account is allowed and retires the old terminal process
    let mut rx_term = live(&hub, "s-term", SessionMode::Terminal, SessionStatus::Running, 0);
    {
        let rt = hub.get("s-term").unwrap();
        let mut i = rt.info.lock().unwrap();
        i.tool = ToolKind::Cursor;
    }
    let cursor_key = accounts
        .save(crate::accounts::SaveAccountRequest {
label: Some("Cursor Key".into()),
            auth_kind: Some(AccountAuthKind::ApiKey),
            api_config: Some(ApiKeyConfig {
                api_key: "crsr_test_key".into(),
                ..Default::default()
            }),
            ..crate::accounts::SaveAccountRequest::for_agent(AgentId::builtin("cursor"))
        })
        .unwrap();
    let switched_term = hub
        .switch_session_account("s-term", &cursor_key.id, Some("manual"), false)
        .unwrap();
    assert_eq!(switched_term.account_id.as_deref(), Some(cursor_key.id.as_str()));
    assert_eq!(switched_term.status, SessionStatus::Exited);
    assert!(matches!(rx_term.try_recv(), Ok(AdapterCmd::Kill)));
}

#[tokio::test]
async fn rate_limit_auto_failover_respects_policy_and_resets() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().join("yi-base");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&base).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let accounts = Arc::new(crate::accounts::test_manager(base, home));
    let hub = Hub::with_accounts(crate::store::Store::open_memory().unwrap(), Default::default(), accounts.clone());

    let dir1 = tmp.path().join("c1");
    let dir2 = tmp.path().join("c2");
    std::fs::create_dir_all(&dir1).unwrap();
    std::fs::create_dir_all(&dir2).unwrap();
    std::fs::write(&dir1.join(".credentials.json"), "{}").unwrap();
    std::fs::write(&dir2.join(".credentials.json"), "{}").unwrap();
    let oauth_a = accounts.save_oauth_from_dir(&AgentId::builtin("claude"), None, Some("Claude A"), Some(&dir1), None, true).unwrap();
    let _api_no_failover = accounts.save(crate::accounts::SaveAccountRequest { agent: AgentId::builtin("claude"),
id: None,
        label: Some("Anthropic API Key".into()),
        auth_kind: Some(AccountAuthKind::ApiKey),
        allow_auto_failover: None, // defaults false
        priority: Some(100),
        api_config: Some(ApiKeyConfig { api_key: "sk-ant-test".into(), ..Default::default() }),
        verified_identity: None,
        activate: false,
    }).unwrap();
    let oauth_b = accounts.save_oauth_from_dir(&AgentId::builtin("claude"), None, Some("Claude B"), Some(&dir2), None, false).unwrap();

    let mut rx = live(&hub, "s-failover", SessionMode::Structured, SessionStatus::Running, 0);
    {
        let rt = hub.get("s-failover").unwrap();
        let mut i = rt.info.lock().unwrap();
        i.tool = ToolKind::Claude;
        i.account_id = Some(oauth_a.id.clone());
        i.account_label = Some(oauth_a.label.clone());
    }
    // Simulate Turn 1 hit limit -> pending_failover skips API Key (allow_auto_failover=false) and picks Claude B
    hub.limit_hit("s-failover", 0, None, Some("five_hour".into()));
    let rt = hub.get("s-failover").unwrap();
    let picked = rt.turn.lock().unwrap().pending_failover.as_ref().map(|(id, _, _)| id.clone());
    assert_eq!(picked.as_deref(), Some(oauth_b.id.as_str()));

    // Completing TurnEnd triggers after_turn which switches account in place; mock next channel to capture failover continue
    // First call after_turn manually right after TurnEnd (before killing old process, set up live idle -> switch retires rx, then send needs launch/mock)
    // Here `switch_session_account` kills `rx`, and `send` will attempt to spawn claude if `cmd` is None; verify switch happened even without spawning binary
    hub.emit("s-failover", 0, EventBody::TurnEnd { stop_reason: None, model: None });
    hub.after_turn("s-failover", 0, None);
    assert_eq!(hub.info("s-failover").unwrap().account_id.as_deref(), Some(oauth_b.id.as_str()));
    assert!(matches!(rx.try_recv(), Ok(AdapterCmd::Kill)));
    // Original account should be marked Limited
    let summary = accounts.list(Some(&AgentId::builtin("claude")), &HashMap::new(), &|_, _| None, false);
    assert_eq!(summary[0].accounts.iter().find(|a| a.id == oauth_a.id).unwrap().state, AccountState::Limited);

    // A clean turn on oauth_b clears failover_tried and Limited state on current account
    accounts.set_runtime_state(&AgentId::builtin("claude"), &oauth_b.id, AccountState::Limited, Some("transient".into()));
    rt.turn.lock().unwrap().failover_tried.push(oauth_a.id.clone());
    hub.emit("s-failover", 0, EventBody::TurnEnd { stop_reason: Some("end_turn".into()), model: None });
    hub.after_turn("s-failover", 0, Some("end_turn"));
    assert!(rt.turn.lock().unwrap().failover_tried.is_empty());
    let summary2 = accounts.list(Some(&AgentId::builtin("claude")), &HashMap::new(), &|_, _| None, false);
    assert_eq!(summary2[0].accounts.iter().find(|a| a.id == oauth_b.id).unwrap().state, AccountState::Ready);
}

#[tokio::test]
async fn switch_account_auto_continue_and_cancel_reason() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().join("yi-base");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&base).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let accounts = Arc::new(crate::accounts::test_manager(base, home));
    accounts.set_policy(&AgentId::builtin("claude"), false).unwrap();

    let mut settings = DaemonSettings {
        ui_lang: Some("zh".into()),
        ..Default::default()
    };
    settings.tools.insert(
        "claude".into(),
        yi_proto::ToolOverride {
            command: tmp.path().join("no-such-claude").display().to_string(),
            ..Default::default()
        },
    );
    let hub = Hub::with_accounts(crate::store::Store::open_memory().unwrap(), settings, accounts.clone());

    let dir1 = tmp.path().join("c1");
    let dir2 = tmp.path().join("c2");
    std::fs::create_dir_all(&dir1).unwrap();
    std::fs::create_dir_all(&dir2).unwrap();
    std::fs::write(dir1.join(".credentials.json"), "{}").unwrap();
    std::fs::write(dir2.join(".credentials.json"), "{}").unwrap();
    let acc_a = accounts
        .save_oauth_from_dir(&AgentId::builtin("claude"), None, Some("Claude A"), Some(&dir1), None, true)
        .unwrap();
    let acc_b = accounts
        .save_oauth_from_dir(&AgentId::builtin("claude"), None, Some("Claude B"), Some(&dir2), None, false)
        .unwrap();

    let _rx1 = live(&hub, "s-switch-1", SessionMode::Structured, SessionStatus::Running, 0);
    {
        let rt = hub.get("s-switch-1").unwrap();
        let mut i = rt.info.lock().unwrap();
        i.tool = ToolKind::Claude;
        i.cwd = tmp.path().display().to_string();
        i.account_id = Some(acc_a.id.clone());
        i.account_label = Some(acc_a.label.clone());
    }
    let resets = now_ms() + 3_600_000;
    let em1 = Emitter { hub: hub.clone(), sid: "s-switch-1".into(), gen: 0 };
    em1.event(crate::adapters::limit_hit(Some(resets), Some("five_hour".into())));
    em1.event(EventBody::TurnEnd { stop_reason: Some("error".into()), model: None });
    assert!(hub.info("s-switch-1").unwrap().auto_resume.is_some());

    // Clicking the already-active account must neither cancel auto_resume nor send a prompt
    let same = hub.switch_session_account_async("s-switch-1", &acc_a.id, true).await.unwrap();
    assert!(same.auto_resume.is_some());
    assert!(!hub.backlog("s-switch-1", 0).unwrap().iter().any(|e| matches!(e.body, EventBody::UserMessage { .. })));

    // Switching without auto_continue cancels auto_resume with "account_switched" (never "manual") and sends no prompt
    let manual = hub.switch_session_account_async("s-switch-1", &acc_b.id, false).await.unwrap();
    assert_eq!(manual.account_id.as_deref(), Some(acc_b.id.as_str()));
    assert!(manual.auto_resume.is_none());
    assert_eq!(limit_phases(&hub, "s-switch-1"), ["hit", "scheduled", "cancelled:account_switched"]);
    assert!(!hub.backlog("s-switch-1", 0).unwrap().iter().any(|e| matches!(e.body, EventBody::UserMessage { .. })));

    // Switching from LimitDock with auto_continue=true cancels auto_resume and emits the continue UserMessage
    let _rx2 = live(&hub, "s-switch-2", SessionMode::Structured, SessionStatus::Running, 0);
    {
        let rt = hub.get("s-switch-2").unwrap();
        let mut i = rt.info.lock().unwrap();
        i.tool = ToolKind::Claude;
        i.cwd = tmp.path().display().to_string();
        i.account_id = Some(acc_b.id.clone());
        i.account_label = Some(acc_b.label.clone());
    }
    let em2 = Emitter { hub: hub.clone(), sid: "s-switch-2".into(), gen: 0 };
    em2.event(crate::adapters::limit_hit(Some(resets), Some("five_hour".into())));
    em2.event(EventBody::TurnEnd { stop_reason: Some("error".into()), model: None });
    assert!(hub.info("s-switch-2").unwrap().auto_resume.is_some());

    let switched = hub.switch_session_account_async("s-switch-2", &acc_a.id, true).await.unwrap();
    assert_eq!(switched.account_id.as_deref(), Some(acc_a.id.as_str()));
    assert!(switched.auto_resume.is_none());
    assert_eq!(limit_phases(&hub, "s-switch-2"), ["hit", "scheduled", "cancelled:account_switched"]);

    let evs = hub.backlog("s-switch-2", 0).unwrap();
    let switched_idx = evs
        .iter()
        .position(|e| matches!(&e.body, EventBody::AccountSwitched { to_id, reason, .. } if to_id == &acc_a.id && reason == "manual"))
        .expect("expected AccountSwitched event");
    let user_idx = evs
        .iter()
        .position(|e| matches!(&e.body, EventBody::UserMessage { text, .. } if text == SWITCH_CONTINUE_ZH))
        .expect("expected continue UserMessage");
    assert!(user_idx > switched_idx);

    // Also check English continue wording
    hub.settings.write().unwrap().ui_lang = Some("en".into());
    assert_eq!(hub.manual_switch_continue_text(&switched), SWITCH_CONTINUE_EN);
}

#[tokio::test]
async fn watch_active_holds_deferred_restart_and_release_until_wakeup_settles() {
    let (hub, em, mut rx) = test_emitter();
    // The deferred relaunch resolves the agent binary; keep it offline so the test doesn't need the CLI installed
    crate::hub::test_hold_launches(&hub);
    let rt = hub.get("s").unwrap();
    {
        let mut i = rt.info.lock().unwrap();
        i.tool = ToolKind::Antigravity;
        i.external_id = Some("ext-1".into());
    }
    rt.proc.lock().unwrap().restart_pending = true;
    rt.turn.lock().unwrap().pending_handoff = Some(
        "<yi-account-handoff>\nold digest\n</yi-account-handoff>".into(),
    );

    let task = BackgroundTask {
        id: "ext-1/task-1".into(),
        kind: "local_bash".into(),
        description: "Run E2E".into(),
        started_at: 1,
        output_file: None,
        unstoppable: true,
        ..Default::default()
    };
    em.background_tasks(vec![task]);
    em.watch_active(true);
    em.event(EventBody::TurnEnd { stop_reason: Some("end_turn".into()), model: None });

    assert_eq!(hub.info("s").unwrap().status, SessionStatus::Idle);
    assert!(rt.proc.lock().unwrap().restart_pending, "after_turn must hold restart while task/watch active");
    assert!(rx.try_recv().is_err(), "adapter must not be killed yet");

    // Task ends -> background_tasks becomes empty, but watch_active is still true waiting for parent wakeup!
    em.background_tasks(vec![]);
    tokio::task::yield_now().await;
    assert!(rt.proc.lock().unwrap().restart_pending, "empty background_tasks must NOT restart while watch_active is true");
    assert!(rx.try_recv().is_err(), "adapter must survive to run its reactive wakeup turn");
    assert!(!Hub::releasable(&rt, &hub.info("s").unwrap(), false), "watch_active session must not be releasable");
    assert!(hub.has_running_host_session(&AgentId::builtin("antigravity")), "watch_active session must block host account probes");

    // Wakeup turn runs and emits fresh reply, then watch finishes and TurnEnd settles
    em.status(SessionStatus::Running, None);
    em.event(EventBody::AssistantText { id: "wake-1".into(), text: "Wakeup handled failure".into() });
    em.watch_active(false);
    assert!(rt.proc.lock().unwrap().restart_pending, "watch_active(false) while Running waits for TurnEnd");
    // Clear external_id as a Level-2 account switch does so relaunch refreshes the account handoff digest
    rt.info.lock().unwrap().external_id = None;
    em.event(EventBody::TurnEnd { stop_reason: Some("end_turn".into()), model: None });
    assert!(!rt.proc.lock().unwrap().restart_pending, "after_turn must consume restart_pending once wakeup finishes");
    // Deferred relaunch runs on tokio's blocking pool so the adapter task can return and process Kill; wait briefly for it to refresh the handoff digest.
    let mut handoff = String::new();
    for _ in 0..100 {
        if let Some(h) = test_pending_handoff(&hub, "s") {
            handoff = h;
            if handoff.contains("Wakeup handled failure") {
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(handoff.contains("Wakeup handled failure"), "deferred relaunch must refresh account handoff digest: {handoff}");
}

#[test]
fn account_switch_defers_while_idle_with_background_tasks_or_watch() {
    let dir = tempfile::tempdir().unwrap();
    let accounts = Arc::new(crate::accounts::test_manager(
        dir.path().to_path_buf(),
        dir.path().to_path_buf(),
    ));
    let hub = Hub::with_accounts(Store::open_memory().unwrap(), DaemonSettings::default(), accounts.clone());
    let acc_b = accounts
        .save(crate::accounts::SaveAccountRequest { agent: AgentId::builtin("antigravity"),
id: None,
            label: Some("Backup".into()),
            auth_kind: Some(AccountAuthKind::ApiKey),
            allow_auto_failover: Some(true),
            priority: Some(1),
            api_config: Some(ApiKeyConfig { api_key: "k".into(), ..Default::default() }),
            verified_identity: None,
            activate: false,
        })
        .unwrap();
    let stored_b = accounts.get_stored(&AgentId::builtin("antigravity"), &acc_b.id).unwrap();

    let mut rx = live(&hub, "s-bg", SessionMode::Structured, SessionStatus::Idle, 0);
    let rt = hub.get("s-bg").unwrap();
    {
        let mut i = rt.info.lock().unwrap();
        i.tool = ToolKind::Antigravity;
        i.external_id = Some("ext-bg".into());
        i.background_tasks = vec![BackgroundTask {
            id: "ext-bg/task-1".into(),
            kind: "local_bash".into(),
            description: "Build".into(),
            started_at: 1,
            output_file: None,
            unstoppable: true,
            ..Default::default()
        }];
    }
    hub.apply_account_switch(&rt, &stored_b, "host_switched", true, true);
    assert!(rx.try_recv().is_err(), "idle session with running background task must NOT be killed");
    assert!(rt.proc.lock().unwrap().restart_pending, "account switch must defer via restart_pending");
    assert_eq!(hub.info("s-bg").unwrap().background_tasks.len(), 1, "background_tasks must stay intact");

    // Same when background_tasks just emptied but watch_active is still true waiting for wakeup
    let mut rx2 = live(&hub, "s-watch", SessionMode::Structured, SessionStatus::Idle, 0);
    let rt2 = hub.get("s-watch").unwrap();
    {
        let mut i = rt2.info.lock().unwrap();
        i.tool = ToolKind::Antigravity;
        i.external_id = Some("ext-watch".into());
    }
    rt2.watch_active.store(true, std::sync::atomic::Ordering::Relaxed);
    hub.apply_account_switch(&rt2, &stored_b, "host_switched", true, true);
    assert!(rx2.try_recv().is_err(), "idle session with active wakeup watch must NOT be killed");
    assert!(rt2.proc.lock().unwrap().restart_pending, "account switch must defer while watch_active");
}

#[test]
fn launch_if_stopped_preserves_existing_process_when_resume_races_deliver() {
    let hub = Hub::new(Store::open_memory().unwrap(), DaemonSettings::default());
    let mut rx = live(&hub, "s-race", SessionMode::Structured, SessionStatus::Starting, 1);
    let rt = hub.get("s-race").unwrap();
    let spec = StartSpec {
        agent: Some(AgentId::builtin("antigravity")),
        tool: ToolKind::Antigravity,
        mode: SessionMode::Structured,
        cwd: std::env::temp_dir(),
        resume: Some("ext-race".into()),
        replay: false,
        replay_skip: 0,
        permission_mode: "default".into(),
        model: None,
        model_config_options: vec![],
        effort: None,
        program: PathBuf::from("agy"),
        command: None,
        extra_args: vec![],
        cols: 120,
        rows: 32,
        tmux: None,
        session_id: None,
        mcp_servers: vec![],
        mcp_fingerprint: String::new(),
        allow_mcp: vec![],
        system_prompt: None,
        system_notice: false,
        memory_prompt: None,
        memory_notice: false,
        client_mcp_instructions: None,
        client_mcp_notice: false,
        env: Default::default(),
        env_unset: vec![],
        account_id: None,
        data_dir: None,
        auth_method: None,
        account_handoff: None,
        fork_session: false,
        fork_fallback_handoff: None,
        acp_agent_id: None,
        acp_agent_name: None,
        acp_login_hint: None,
        acp_pass_mcp: true,
        acp_bypass_args: vec![],
        acp_bypass_env: Default::default(),
        display_name: "Antigravity".into(),
        sample_process_tree: false,
    };
    let before_gen = rt.proc.lock().unwrap().generation;
    let returned_tx = hub.launch_if_stopped(&rt, spec).unwrap();
    assert_eq!(rt.proc.lock().unwrap().generation, before_gen, "must not bump generation when a process is already running");
    returned_tx.send(AdapterCmd::Send(Prompt { text: "继续".into(), images: vec![] })).unwrap();
    assert!(matches!(rx.try_recv(), Ok(AdapterCmd::Send(p)) if p.text == "继续"));
}

#[tokio::test]
async fn clear_resets_pending_handoff_and_failover_state() {
    let hub = Hub::new(
        Store::open_memory().unwrap(),
        DaemonSettings { session_auto_rename: Some(false), ..Default::default() },
    );
    let rx = live(&hub, "s-clear", SessionMode::Structured, SessionStatus::Idle, 1);
    let rt = hub.get("s-clear").unwrap();
    rt.turn.lock().unwrap().pending_handoff = Some("<yi-account-handoff>\nstale summary\n</yi-account-handoff>".into());
    rt.turn.lock().unwrap().pending_failover = Some(("acc-2".into(), None, None));
    rt.turn.lock().unwrap().failover_tried.push("acc-1".into());
    rt.turn.lock().unwrap().limit_probing = true;

    drop(rx);
    hub.clear("s-clear").await.unwrap();

    assert!(rt.turn.lock().unwrap().pending_handoff.is_none());
    assert!(rt.turn.lock().unwrap().pending_failover.is_none());
    assert!(rt.turn.lock().unwrap().failover_tried.is_empty());
    assert!(!rt.turn.lock().unwrap().limit_probing);

    let (tx2, mut rx2) = mpsc::unbounded_channel();
    rt.proc.lock().unwrap().cmd = Some(tx2);
    rt.info.lock().unwrap().status = SessionStatus::Idle;
    hub.send("s-clear", "fresh prompt", vec![], false, None).unwrap();
    assert!(matches!(rx2.try_recv(), Ok(AdapterCmd::Send(p)) if p.text == "fresh prompt"));
}

#[tokio::test]
async fn turn_checkpoints_capture_diff_and_cleanup() {
    let d = tempfile::tempdir().unwrap();
    let repo = d.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let run = |a: &[&str]| {
        let st = std::process::Command::new("git")
            .args(a)
            .current_dir(&repo)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .status()
            .unwrap();
        assert!(st.success(), "{a:?}");
    };
    run(&["init", "-q", "-b", "main"]);
    run(&["config", "user.email", "t@t"]);
    run(&["config", "user.name", "t"]);
    run(&["config", "core.autocrlf", "false"]);
    std::fs::write(repo.join("app.txt"), "v0\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "init"]);
    let cwd = repo.to_string_lossy().to_string();

    let sid = "00000000-0000-0000-0000-000000000001";
    let hub = Hub::new(Store::open_memory().unwrap(), DaemonSettings::default());
    let mut rx = live(&hub, sid, SessionMode::Structured, SessionStatus::Idle, 1);
    hub.get(sid).unwrap().info.lock().unwrap().cwd = cwd.clone();

    // Turn with no file changes should not record a checkpoint or leave refs behind
    hub.send(sid, "Read-only question", vec![], false, None).unwrap();
    assert!(matches!(rx.try_recv(), Ok(AdapterCmd::Send(_))));
    hub.emit(sid, 0, EventBody::AssistantText { id: "a0".into(), text: "Just answering".into() });
    hub.emit(sid, 0, EventBody::TurnEnd { stop_reason: Some("end_turn".into()), model: None });
    assert!(hub.info(sid).unwrap().checkpoints.is_empty());

    // Turn 1: edits app.txt -> v1
    hub.send(sid, "First edit", vec![], false, None).unwrap();
    assert!(matches!(rx.try_recv(), Ok(AdapterCmd::Send(_))));
    std::fs::write(repo.join("app.txt"), "v1\n").unwrap();
    hub.emit(sid, 0, EventBody::AssistantText { id: "a1".into(), text: "Updated to v1".into() });
    hub.emit(sid, 0, EventBody::TurnEnd { stop_reason: Some("end_turn".into()), model: None });

    // Turn 2: edits app.txt -> v2 and adds extra.txt
    hub.send(sid, "Second edit", vec![], false, None).unwrap();
    assert!(matches!(rx.try_recv(), Ok(AdapterCmd::Send(_))));
    std::fs::write(repo.join("app.txt"), "v2\n").unwrap();
    std::fs::write(repo.join("extra.txt"), "new file\n").unwrap();
    hub.emit(sid, 0, EventBody::AssistantText { id: "a2".into(), text: "Updated to v2".into() });
    hub.emit(sid, 0, EventBody::TurnEnd { stop_reason: Some("end_turn".into()), model: None });

    let info = hub.info(sid).unwrap();
    assert_eq!(info.checkpoints.len(), 2);
    assert_eq!(info.checkpoints[0].turn, 1);
    assert_eq!(info.checkpoints[0].files_changed, 1);
    assert!(info.checkpoints[0].end_ref.is_some());
    assert_eq!(info.checkpoints[1].turn, 2);
    assert_eq!(info.checkpoints[1].files_changed, 2);
    assert!(info.checkpoints[1].end_ref.is_some());

    // Turn 2 diff only sees Turn 2's changes (v1 -> v2 + extra.txt)
    let c2 = &info.checkpoints[1];
    let diff = crate::gitops::ref_diff(&cwd, &c2.base_ref, c2.end_ref.as_deref().unwrap(), true, None).unwrap();
    assert_eq!(diff["files"].as_array().unwrap().len(), 2);

    // /clear removes all checkpoints and hidden refs
    drop(rx);
    hub.clear(sid).await.unwrap();
    assert!(hub.info(sid).unwrap().checkpoints.is_empty());
    let out = std::process::Command::new("git")
        .args(["for-each-ref", "refs/yi/checkpoints/"])
        .current_dir(&repo)
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).trim().is_empty());
}

#[tokio::test]
async fn side_chat_inherits_parent_context_and_cascades_delete() {
    let hub = Hub::new(crate::store::Store::open_memory().unwrap(), DaemonSettings::default());
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().display().to_string();

    // Reject invalid side chat configurations (non-existent parent, non-chat tool, nested side chat).
    // Standalone side chats without `parent_id` (used by Notes AI Side-Chat) are allowed for AI chat tools.
    assert!(hub
        .create(CreateParams {
            tool: "claude".into(),
            cwd: cwd.clone(),
            parent_id: Some("missing-parent".into()),
            side_chat: true,
            ..Default::default()
        })
        .is_err());
    assert!(hub
        .create(CreateParams {
            tool: "files".into(),
            cwd: cwd.clone(),
            side_chat: true,
            ..Default::default()
        })
        .is_err());
    assert!(hub
        .create(CreateParams {
            tool: "files".into(),
            cwd: cwd.clone(),
            parent_id: Some("p".into()),
            side_chat: true,
            ..Default::default()
        })
        .is_err());

    // Set up a running parent session with conversation history
    let _parent_rx = live(&hub, "parent", SessionMode::Structured, SessionStatus::Running, 1);
    {
        let rt = hub.get("parent").unwrap();
        let mut info = rt.info.lock().unwrap();
        info.cwd = cwd.clone();
        info.title = "Refactor queue persistence".into();
        hub.store.save_session(&info).unwrap();
    }
    hub.emit("parent", 0, EventBody::UserMessage { text: "Persist session queue in SQLite".into(), images: vec![], origin: None });
    hub.emit("parent", 0, EventBody::AssistantText { id: "a1".into(), text: "Updated store.rs with queues table".into() });

    // Digest includes parent title, status, and recent events
    let digest = hub.side_context_digest("parent");
    assert!(digest.starts_with("<yi-side-context>") && digest.ends_with("</yi-side-context>"), "{digest}");
    assert!(digest.contains("Refactor queue persistence"), "{digest}");
    assert!(digest.contains("Persist session queue in SQLite"), "{digest}");
    assert!(digest.contains("Updated store.rs with queues table"), "{digest}");

    // Seed a child side chat, inject side context, and verify deliver() sends context to adapter without polluting UserMessage
    let mut side_rx = live(&hub, "side-1", SessionMode::Structured, SessionStatus::Idle, 1);
    {
        let rt = hub.get("side-1").unwrap();
        {
            let mut info = rt.info.lock().unwrap();
            info.cwd = cwd.clone();
            info.parent_id = Some("parent".into());
            info.side_chat = true;
            hub.store.save_session(&info).unwrap();
        }
        rt.turn.lock().unwrap().pending_handoff = Some(digest);
    }

    // Reject nesting a side chat inside another side chat
    assert!(hub
        .create(CreateParams {
            tool: "claude".into(),
            cwd: cwd.clone(),
            parent_id: Some("side-1".into()),
            side_chat: true,
            ..Default::default()
        })
        .is_err());

    hub.send("side-1", "Why does deliver() split locks?", vec![], false, None).unwrap();
    let sent = match side_rx.try_recv().unwrap() {
        AdapterCmd::Send(p) => p.text,
        other => panic!("unexpected adapter cmd: {other:?}"),
    };
    assert!(sent.contains("<yi-side-context>"), "{sent}");
    assert!(sent.ends_with("Why does deliver() split locks?"), "{sent}");

    // Stored UserMessage stays clean and no checkpoints are recorded for side chats
    let evs = hub.backlog("side-1", 0).unwrap();
    let user_text = evs.iter().find_map(|e| match &e.body {
        EventBody::UserMessage { text, .. } => Some(text.as_str()),
        _ => None,
    });
    assert_eq!(user_text, Some("Why does deliver() split locks?"));
    assert!(hub.info("side-1").unwrap().checkpoints.is_empty());

    // Deleting parent cascades to side chats
    hub.delete("parent").unwrap();
    assert!(hub.info("side-1").is_err());
}

#[tokio::test]
async fn side_chat_digest_captures_live_deltas_and_budget_prioritizes_first_and_latest() {
    let hub = Hub::new(crate::store::Store::open_memory().unwrap(), DaemonSettings::default());
    let _parent_rx = live(&hub, "parent", SessionMode::Structured, SessionStatus::Running, 1);

    // Emit first goal + many bulky middle messages (>16k chars) + latest Q&A + live streaming delta
    hub.emit("parent", 0, EventBody::UserMessage {
        text: "ORIGINAL_GOAL_TOKEN: migrate billing API to v2".into(),
        images: vec![],
        origin: None,
    });
    for i in 1..=12 {
        let filler = format!("MIDDLE_BLOCK_{i:02} {}", "x".repeat(1600));
        hub.emit("parent", 0, EventBody::AssistantText {
            id: format!("mid-{i}"),
            text: filler,
        });
    }
    hub.emit("parent", 0, EventBody::UserMessage {
        text: "LATEST_USER_TOKEN: check invoice retries".into(),
        images: vec![],
        origin: None,
    });
    hub.emit("parent", 0, EventBody::AssistantText {
        id: "last-a".into(),
        text: "LATEST_ASSISTANT_TOKEN: updated invoices.ts".into(),
    });
    hub.emit("parent", 0, EventBody::assistant_delta("stream-1", "STREAMING_NOW: running billing "));
    hub.emit("parent", 0, EventBody::assistant_delta("stream-1", "test suite..."));

    let digest = hub.side_context_digest("parent");
    assert!(digest.contains("do NOT continue, finish, or redo the main conversation's task"), "{digest}");
    assert!(digest.contains("ORIGINAL_GOAL_TOKEN"), "must retain first user goal");
    assert!(digest.contains("LATEST_USER_TOKEN"), "must retain latest user message");
    assert!(digest.contains("LATEST_ASSISTANT_TOKEN"), "must retain latest assistant reply");
    assert!(digest.contains("STREAMING_NOW: running billing test suite..."), "must include live streaming output");
    assert!(digest.contains("Latest omitted seqs:"), "must report omitted seqs for on-demand recovery");
    assert!(digest.contains("yi_call") && digest.contains("session.read"), "must guide model to yi_console session.read");

    // Finalizing stream-1 clears it from live_text_snapshot
    hub.emit("parent", 0, EventBody::AssistantText {
        id: "stream-1".into(),
        text: "Final test output".into(),
    });
    assert!(hub.live_text_snapshot("parent").is_empty());
}

#[tokio::test]
async fn side_chat_native_fork_eligibility_and_session_mcp_family_isolation() {
    let hub = Hub::new(crate::store::Store::open_memory().unwrap(), DaemonSettings::default());
    let _parent_rx = live(&hub, "parent", SessionMode::Structured, SessionStatus::Idle, 1);
    let _side_rx = live(&hub, "side-1", SessionMode::Structured, SessionStatus::Idle, 1);
    let _other_rx = live(&hub, "unrelated", SessionMode::Structured, SessionStatus::Idle, 1);

    {
        let prt = hub.get("parent").unwrap();
        let mut pinfo = prt.info.lock().unwrap();
        pinfo.tool = ToolKind::Claude;
        pinfo.title = "Main billing work".into();
        pinfo.external_id = Some("claude-parent-uuid".into());
        pinfo.account_id = Some("acc-1".into());
        hub.store.save_session(&pinfo).unwrap();

        let srt = hub.get("side-1").unwrap();
        let mut sinfo = srt.info.lock().unwrap();
        sinfo.tool = ToolKind::Claude;
        sinfo.title = "Side question".into();
        sinfo.parent_id = Some("parent".into());
        sinfo.side_chat = true;
        sinfo.external_id = None;
        sinfo.account_id = Some("acc-1".into());
        hub.store.save_session(&sinfo).unwrap();
    }

    // Eligible when parent is idle, same tool/account, and has external_id
    let side_info = hub.info("side-1").unwrap();
    assert_eq!(
        hub.can_native_fork_side(&side_info),
        Some(("parent".into(), "claude-parent-uuid".into()))
    );
    // Once the side chat has its own external_id, it resumes itself instead of forking again
    let mut already_started = side_info.clone();
    already_started.external_id = Some("side-own-uuid".into());
    assert!(hub.can_native_fork_side(&already_started).is_none());

    // Ineligible when parent is running
    {
        let prt = hub.get("parent").unwrap();
        prt.info.lock().unwrap().status = SessionStatus::Running;
    }
    assert!(hub.can_native_fork_side(&side_info).is_none());

    // Ineligible across tools or accounts even when parent is idle again
    {
        let prt = hub.get("parent").unwrap();
        prt.info.lock().unwrap().status = SessionStatus::Idle;
    }
    let mut cross_tool = side_info.clone();
    cross_tool.tool = ToolKind::Codex;
    assert!(hub.can_native_fork_side(&cross_tool).is_none());
    let mut diff_acc = side_info.clone();
    diff_acc.account_id = Some("acc-2".into());
    assert!(hub.can_native_fork_side(&diff_acc).is_none());

    // Pi supports native `--fork` side chats as well
    {
        let prt = hub.get("parent").unwrap();
        let mut pinfo = prt.info.lock().unwrap();
        pinfo.tool = ToolKind::Pi;
        pinfo.external_id = Some("pi-parent-uuid".into());
        pinfo.account_id = None;
        hub.store.save_session(&pinfo).unwrap();
    }
    let mut pi_side = side_info.clone();
    pi_side.tool = ToolKind::Pi;
    pi_side.account_id = None;
    assert_eq!(
        hub.can_native_fork_side(&pi_side),
        Some(("parent".into(), "pi-parent-uuid".into()))
    );
    // Restore parent back to Claude for subsequent assertions
    {
        let prt = hub.get("parent").unwrap();
        let mut pinfo = prt.info.lock().unwrap();
        pinfo.tool = ToolKind::Claude;
        pinfo.external_id = Some("claude-parent-uuid".into());
        pinfo.account_id = Some("acc-1".into());
        hub.store.save_session(&pinfo).unwrap();
    }

    // Populate parent + unrelated sessions and verify yi_session MCP gateway
    let long_reply = format!("HEAD_{}_TAIL", "a".repeat(500));
    let seq_user = hub.emit_returning_seq("parent", 0, EventBody::UserMessage {
        text: "Explain auth flow".into(),
        images: vec![],
        origin: None,
    });
    hub.emit("parent", 0, EventBody::ToolCall {
        id: "tc1".into(),
        name: "Read".into(),
        title: "src/auth.rs".into(),
        input: json!({}),
        diffs: vec![],
    });
    let seq_reply = hub.emit_returning_seq("parent", 0, EventBody::AssistantText {
        id: "a1".into(),
        text: long_reply.clone(),
    });
    hub.emit("parent", 0, EventBody::assistant_delta("live-1", "Checking refresh token..."));
    hub.emit("unrelated", 0, EventBody::UserMessage {
        text: "TOP_SECRET_OTHER_SESSION".into(),
        images: vec![],
        origin: None,
    });

    let tmp = tempfile::tempdir().unwrap();
    let smcp = crate::session_mcp::SessionMcp::new(tmp.path().to_path_buf());
    smcp.ensure_session("side-1").unwrap();
    let ticket_val: Value =
        serde_json::from_slice(&std::fs::read(tmp.path().join("side-1.json")).unwrap()).unwrap();
    let ticket = ticket_val["ticket"].as_str().unwrap();

    // 1) Side chat defaults to reading its parent, includes liveText and hides ToolCall in messages view
    let res = smcp
        .mcp(
            &hub,
            "side-1",
            ticket,
            json!({"method": "tools/call", "params": {"name": "session_read", "arguments": {}}}),
        )
        .unwrap();
    assert_eq!(res["isError"], false);
    assert_eq!(res["structuredContent"]["session"]["sessionId"], "parent");
    assert_eq!(res["structuredContent"]["session"]["liveText"], "Checking refresh token...");
    let items = res["structuredContent"]["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["seq"], seq_user);
    assert_eq!(items[1]["seq"], seq_reply);

    // 2) activity view includes ToolCall
    let act_res = smcp
        .mcp(
            &hub,
            "side-1",
            ticket,
            json!({"method": "tools/call", "params": {"name": "session_read", "arguments": {"view": "activity"}}}),
        )
        .unwrap();
    assert_eq!(act_res["structuredContent"]["items"].as_array().unwrap().len(), 3);

    // 3) Single-item slice pagination by seq + textOffset
    let slice1 = smcp
        .mcp(
            &hub,
            "side-1",
            ticket,
            json!({"method": "tools/call", "params": {"name": "session_read", "arguments": {"seq": seq_reply, "maxCharsPerItem": 200}}}),
        )
        .unwrap();
    assert_eq!(slice1["structuredContent"]["items"][0]["truncated"], true);
    let next_off = slice1["structuredContent"]["items"][0]["nextTextOffset"].as_u64().unwrap();
    assert_eq!(next_off, 200);
    let slice2 = smcp
        .mcp(
            &hub,
            "side-1",
            ticket,
            json!({"method": "tools/call", "params": {"name": "session_read", "arguments": {"seq": seq_reply, "textOffset": next_off, "maxCharsPerItem": 400}}}),
        )
        .unwrap();
    assert_eq!(slice2["structuredContent"]["items"][0]["truncated"], false);
    assert!(slice2["structuredContent"]["items"][0]["text"].as_str().unwrap().ends_with("_TAIL"));

    // 4) Unrelated session is strictly refused
    let denied = smcp
        .mcp(
            &hub,
            "side-1",
            ticket,
            json!({"method": "tools/call", "params": {"name": "session_read", "arguments": {"sessionId": "unrelated"}}}),
        )
        .unwrap();
    assert_eq!(denied["isError"], true);
    assert!(!denied["content"][0]["text"].as_str().unwrap().contains("TOP_SECRET"));

    // 5) session_list_related returns parent + side-1, excluding unrelated
    let rel = smcp
        .mcp(
            &hub,
            "side-1",
            ticket,
            json!({"method": "tools/call", "params": {"name": "session_list_related", "arguments": {}}}),
        )
        .unwrap();
    let rel_ids: Vec<&str> = rel["structuredContent"]["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["sessionId"].as_str())
        .collect();
    assert_eq!(rel_ids, vec!["parent", "side-1"]);
}

#[test]
fn session_read_grants_open_only_user_granted_sessions() {
    let hub = Hub::new(crate::store::Store::open_memory().unwrap(), DaemonSettings::default());
    let _a = live(&hub, "caller", SessionMode::Structured, SessionStatus::Idle, 1);
    let _s = live(&hub, "caller-side", SessionMode::Structured, SessionStatus::Idle, 1);
    let _t = live(&hub, "target", SessionMode::Structured, SessionStatus::Idle, 1);
    let _ts = live(&hub, "target-side", SessionMode::Structured, SessionStatus::Idle, 1);
    let _o = live(&hub, "other", SessionMode::Structured, SessionStatus::Idle, 1);
    for (kid, parent) in [("caller-side", "caller"), ("target-side", "target")] {
        let rt = hub.get(kid).unwrap();
        let mut info = rt.info.lock().unwrap();
        info.parent_id = Some(parent.into());
        info.side_chat = true;
        hub.store.save_session(&info).unwrap();
    }
    hub.emit("target", 0, EventBody::UserMessage { text: "Plan the DB migration".into(), images: vec![], origin: None });
    hub.emit("target", 0, EventBody::AssistantText { id: "a1".into(), text: "MIGRATION_PLAN_V2".into() });
    hub.emit("other", 0, EventBody::UserMessage { text: "TOP_SECRET_OTHER".into(), images: vec![], origin: None });

    let tmp = tempfile::tempdir().unwrap();
    let smcp = crate::session_mcp::SessionMcp::new(tmp.path().to_path_buf());
    let ticket_of = |sid: &str| {
        smcp.ensure_session(sid).unwrap();
        let v: Value = serde_json::from_slice(&std::fs::read(tmp.path().join(format!("{sid}.json"))).unwrap()).unwrap();
        v["ticket"].as_str().unwrap().to_string()
    };
    let read = |sid: &str, target: &str| {
        smcp.mcp(&hub, sid, &ticket_of(sid), json!({"method": "tools/call", "params": {"name": "session_read", "arguments": {"sessionId": target}}}))
            .unwrap()
    };

    // Before any grant: refused
    assert_eq!(read("caller", "target")["isError"], true);

    crate::session_mcp::grant(&hub, "caller", "target").unwrap();
    let ok = read("caller", "target");
    assert_eq!(ok["isError"], false);
    assert!(ok["content"][0]["text"].as_str().unwrap().contains("MIGRATION_PLAN_V2"));
    // The grant covers the target's side chats and is inherited by the caller's side chats
    assert_eq!(read("caller", "target-side")["isError"], false);
    assert_eq!(read("caller-side", "target")["isError"], false);
    // Unrelated sessions stay closed, and grants are one-way
    let denied = read("caller", "other");
    assert_eq!(denied["isError"], true);
    assert!(!denied["content"][0]["text"].as_str().unwrap().contains("TOP_SECRET"));
    assert_eq!(read("target", "caller")["isError"], true);

    // Listed in session_list_related and session.readGrants
    let rel = smcp
        .mcp(&hub, "caller", &ticket_of("caller"), json!({"method": "tools/call", "params": {"name": "session_list_related", "arguments": {}}}))
        .unwrap();
    assert!(rel["structuredContent"]["sessions"].as_array().unwrap().iter().any(|r| r["sessionId"] == "target" && r["role"] == "granted"));
    let side_grants = crate::session_mcp::list_grants(&hub, "caller-side").unwrap();
    assert_eq!(side_grants[0]["sessionId"], "target");
    assert_eq!(side_grants[0]["inherited"], true);
    // Granted both directly and through the parent: both rows are listed
    crate::session_mcp::grant(&hub, "caller-side", "target").unwrap();
    let both = crate::session_mcp::list_grants(&hub, "caller-side").unwrap();
    assert_eq!(both.as_array().unwrap().len(), 2);
    crate::session_mcp::revoke(&hub, "caller-side", "target").unwrap();

    // Digest carries the latest reply
    assert!(crate::session_mcp::reference_digest(&hub, "target").unwrap().contains("MIGRATION_PLAN_V2"));

    // Bot sessions can't be granted anything
    hub.get("other").unwrap().info.lock().unwrap().bot =
        Some(BotLink { bot_id: "b".into(), bot_name: "b".into(), role: "bot".into(), task_id: None, client_id: "c".into() });
    assert!(crate::session_mcp::grant(&hub, "other", "target").is_err());

    // Revoke, then deleting a session clears its grants
    crate::session_mcp::revoke(&hub, "caller", "target").unwrap();
    assert_eq!(read("caller", "target")["isError"], true);
    crate::session_mcp::grant(&hub, "caller", "target").unwrap();
    hub.store.delete_session("target").unwrap();
    assert!(!hub.store.has_session_read("caller", "target").unwrap());
}

#[test]
fn session_read_pagination_scans_past_invisible_events_in_both_directions() {
    let hub = Hub::new(crate::store::Store::open_memory().unwrap(), DaemonSettings::default());
    let _parent_rx = live(&hub, "parent", SessionMode::Structured, SessionStatus::Idle, 1);
    let _side_rx = live(&hub, "side-1", SessionMode::Structured, SessionStatus::Running, 1);
    {
        let side = hub.get("side-1").unwrap();
        let mut info = side.info.lock().unwrap();
        info.parent_id = Some("parent".into());
        info.side_chat = true;
        hub.store.save_session(&info).unwrap();
    }
    let seq_user = hub.emit_returning_seq("parent", 0, EventBody::UserMessage {
        text: "First user question".into(),
        images: vec![],
        origin: None,
    });
    for i in 0..500 {
        hub.emit("parent", 0, EventBody::ToolCall {
            id: format!("tc-{i}"),
            name: "Read".into(),
            title: format!("file-{i}.rs"),
            input: json!({}),
            diffs: vec![],
        });
    }
    let seq_reply = hub.emit_returning_seq("parent", 0, EventBody::AssistantText {
        id: "a-end".into(),
        text: "Final summary".into(),
    });

    let tmp = tempfile::tempdir().unwrap();
    let smcp = crate::session_mcp::SessionMcp::new(tmp.path().to_path_buf());
    smcp.ensure_session("side-1").unwrap();
    let ticket_val: Value =
        serde_json::from_slice(&std::fs::read(tmp.path().join("side-1.json")).unwrap()).unwrap();
    let ticket = ticket_val["ticket"].as_str().unwrap();

    // Newest-first: limit=1 gets the reply with earlierSeq + hasMore=true, then paging scans past 500 ToolCalls to seq_user
    let p1 = smcp.mcp(&hub, "side-1", ticket, json!({
        "method": "tools/call",
        "params": {"name": "session_read", "arguments": {"view": "messages", "limit": 1}}
    })).unwrap();
    assert_eq!(p1["structuredContent"]["items"][0]["seq"], seq_reply);
    assert_eq!(p1["structuredContent"]["hasMore"], true);
    let earlier = p1["structuredContent"]["earlierSeq"].as_i64().unwrap();

    let p2 = smcp.mcp(&hub, "side-1", ticket, json!({
        "method": "tools/call",
        "params": {"name": "session_read", "arguments": {"view": "messages", "beforeSeq": earlier, "limit": 1}}
    })).unwrap();
    assert_eq!(p2["structuredContent"]["items"][0]["seq"], seq_user);
    assert_eq!(p2["structuredContent"]["earlierSeq"], Value::Null);
    assert_eq!(p2["structuredContent"]["hasMore"], false);

    // Oldest-first: afterSeq=0 gets seq_user with nextSeq + hasMore=true, then paging scans past 500 ToolCalls to seq_reply
    let f1 = smcp.mcp(&hub, "side-1", ticket, json!({
        "method": "tools/call",
        "params": {"name": "session_read", "arguments": {"view": "messages", "afterSeq": 0, "limit": 1}}
    })).unwrap();
    assert_eq!(f1["structuredContent"]["items"][0]["seq"], seq_user);
    assert_eq!(f1["structuredContent"]["hasMore"], true);
    let next_seq = f1["structuredContent"]["nextSeq"].as_i64().unwrap();

    let f2 = smcp.mcp(&hub, "side-1", ticket, json!({
        "method": "tools/call",
        "params": {"name": "session_read", "arguments": {"view": "messages", "afterSeq": next_seq, "limit": 1}}
    })).unwrap();
    assert_eq!(f2["structuredContent"]["items"][0]["seq"], seq_reply);
    assert_eq!(f2["structuredContent"]["hasMore"], false);
}

#[tokio::test]
async fn side_chat_excluded_from_search_and_notify_carries_parent_hints() {
    let hub = Hub::new(crate::store::Store::open_memory().unwrap(), DaemonSettings::default());
    let _parent_rx = live(&hub, "parent", SessionMode::Structured, SessionStatus::Idle, 1);
    let _side_rx = live(&hub, "side-1", SessionMode::Structured, SessionStatus::Running, 1);

    {
        let prt = hub.get("parent").unwrap();
        let mut pinfo = prt.info.lock().unwrap();
        pinfo.title = "Main session".into();
        hub.store.save_session(&pinfo).unwrap();

        let srt = hub.get("side-1").unwrap();
        let mut sinfo = srt.info.lock().unwrap();
        sinfo.title = "Side question".into();
        sinfo.parent_id = Some("parent".into());
        sinfo.side_chat = true;
        hub.store.save_session(&sinfo).unwrap();
    }

    hub.emit(
        "parent",
        0,
        EventBody::UserMessage {
            text: "unique_needle parent hit".into(),
            images: vec![],
            origin: None,
        },
    );
    hub.emit(
        "side-1",
        0,
        EventBody::UserMessage {
            text: "unique_needle side hidden hit".into(),
            images: vec![],
            origin: None,
        },
    );

    let hits = hub.search("unique_needle", 10).unwrap();
    let hit_ids: Vec<&str> = hits
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["sessionId"].as_str())
        .collect();
    assert_eq!(hit_ids, vec!["parent"]);

    let sess_hits = hub
        .search_sessions("unique_needle", SearchSessionScope::Host, 10)
        .unwrap();
    assert_eq!(sess_hits.len(), 1);
    assert_eq!(sess_hits[0].session_id, "parent");
    assert_eq!(sess_hits[0].match_count, 1);
    assert!(sess_hits[0].snippet.contains("unique_needle"));

    let mut bus_rx = hub.bus.subscribe();
    hub.emit(
        "side-1",
        0,
        EventBody::PermissionRequest {
            request_id: "req-1".into(),
            tool_name: "Bash".into(),
            title: "git grep -n openCanvas".into(),
            title_detail: None,
            input: json!({ "command": "git grep -n openCanvas" }),
            options: vec![],
            questions: vec![],
        },
    );
    hub.emit(
        "side-1",
        0,
        EventBody::TurnEnd {
            stop_reason: Some("end_turn".into()),
            model: None,
        },
    );

    let mut notices = Vec::new();
    while let Ok(msg) = bus_rx.try_recv() {
        if msg.method == methods::EV_NOTIFY {
            notices.push(msg.params.clone());
        }
    }
    assert_eq!(notices.len(), 2);
    assert_eq!(notices[0]["sessionId"], "side-1");
    assert_eq!(notices[0]["kind"], "permission");
    assert_eq!(notices[0]["parentId"], "parent");
    assert_eq!(notices[0]["sideChat"], true);
    assert_eq!(notices[1]["sessionId"], "side-1");
    assert_eq!(notices[1]["kind"], "turn_end");
    assert_eq!(notices[1]["parentId"], "parent");
    assert_eq!(notices[1]["sideChat"], true);
}

#[tokio::test]
async fn account_switch_preserves_session_updated_at() {
    let tmp = tempfile::tempdir().unwrap();
    let accounts = Arc::new(crate::accounts::test_manager(
        tmp.path().join("yi-base"),
        tmp.path().join("home"),
    ));
    let hub = Hub::with_accounts(Store::open_memory().unwrap(), DaemonSettings::default(), accounts.clone());
    let dir_a = tmp.path().join("codex-a");
    let dir_b = tmp.path().join("codex-b");
    std::fs::create_dir_all(&dir_a).unwrap();
    std::fs::create_dir_all(&dir_b).unwrap();
    std::fs::write(dir_a.join("auth.json"), r#"{"tokens":{"access_token":"tok-a"}}"#).unwrap();
    std::fs::write(dir_b.join("auth.json"), r#"{"tokens":{"access_token":"tok-b"}}"#).unwrap();
    let acc_a = accounts.save_oauth_from_dir(&AgentId::builtin("codex"), None, Some("Codex A"), Some(&dir_a), None, true).unwrap();
    let acc_b = accounts.save_oauth_from_dir(&AgentId::builtin("codex"), None, Some("Codex B"), Some(&dir_b), None, false).unwrap();

    let _rx = live(&hub, "s-upd", SessionMode::Structured, SessionStatus::Idle, 12345);
    {
        let rt = hub.get("s-upd").unwrap();
        let mut i = rt.info.lock().unwrap();
        i.tool = ToolKind::Codex;
        i.account_id = Some(acc_a.id.clone());
        i.account_label = Some(acc_a.label.clone());
    }
    let mut bus = hub.bus.subscribe();

    // Switch twice in a row so any stale in-memory updated_at would surface on the second save/broadcast.
    let s1 = hub.switch_session_account("s-upd", &acc_b.id, Some("manual"), false).unwrap();
    let s2 = hub.switch_session_account("s-upd", &acc_a.id, Some("manual"), false).unwrap();

    assert_eq!(s1.updated_at, 12345);
    assert_eq!(s2.updated_at, 12345);
    assert_eq!(hub.info("s-upd").unwrap().updated_at, 12345);
    assert!(updates(&mut bus).iter().all(|i| i.updated_at == 12345));
    assert_eq!(hub.store.load_sessions().unwrap().into_iter().find(|i| i.id == "s-upd").unwrap().updated_at, 12345);

    let evs = hub.backlog("s-upd", 0).unwrap();
    let sw_count = evs.iter().filter(|e| matches!(e.body, EventBody::AccountSwitched { .. })).count();
    assert_eq!(sw_count, 2);
}

#[tokio::test]
async fn passive_host_sync_skips_exited_timeline_and_builds_handoff_lazily() {
    let tmp = tempfile::tempdir().unwrap();
    let mut settings = DaemonSettings::default();
    settings.memory.enabled = false;
    let fake_agy = tmp.path().join("agy");
    std::fs::write(&fake_agy, "").unwrap();
    settings.tools.insert(
        "antigravity".into(),
        yi_proto::ToolOverride {
            command: fake_agy.display().to_string(),
            ..Default::default()
        },
    );
    let accounts = Arc::new(crate::accounts::test_manager(
        tmp.path().join("yi-base"),
        tmp.path().join("home"),
    ));
    let hub = Hub::with_accounts(Store::open_memory().unwrap(), settings, accounts.clone());

    let snap_a = crate::accounts::SnapshotBundle {
        files: [(".gemini/antigravity-cli/antigravity-oauth-token".into(), "eyJ0b2tlbiI6ImEifQ==".into())]
            .into_iter()
            .collect(),
        ..Default::default()
    };
    let snap_b = crate::accounts::SnapshotBundle {
        files: [(".gemini/antigravity-cli/antigravity-oauth-token".into(), "eyJ0b2tlbiI6ImIifQ==".into())]
            .into_iter()
            .collect(),
        ..Default::default()
    };
    let acc_a = accounts
        .save_oauth_from_dir(&AgentId::builtin("antigravity"), None, Some("Google A"), None, Some(snap_a), true)
        .unwrap();
    let acc_b = accounts
        .save_oauth_from_dir(&AgentId::builtin("antigravity"), None, Some("Google B"), None, Some(snap_b), false)
        .unwrap();

    // Exited Antigravity session with prior conversation
    let _rx_exited = live(&hub, "s-exited", SessionMode::Structured, SessionStatus::Idle, 100);
    {
        let rt = hub.get("s-exited").unwrap();
        let mut i = rt.info.lock().unwrap();
        i.tool = ToolKind::Antigravity;
        i.cwd = tmp.path().display().to_string();
        i.account_id = Some(acc_a.id.clone());
        i.account_label = Some(acc_a.label.clone());
    }
    hub.emit("s-exited", 0, EventBody::UserMessage { text: "old user task".into(), images: vec![], origin: None });
    hub.emit("s-exited", 0, EventBody::AssistantText { id: "a1".into(), text: "old assistant reply".into() });
    hub.emit("s-exited", 0, EventBody::TurnEnd { stop_reason: Some("end_turn".into()), model: None });
    {
        let rt = hub.get("s-exited").unwrap();
        rt.proc.lock().unwrap().cmd = None;
        let mut i = rt.info.lock().unwrap();
        i.status = SessionStatus::Exited;
        i.external_id = Some("ext-old".into());
        i.updated_at = 55555;
        hub.store.save_session(&i).unwrap();
    }
    let exited_seq_before = hub.info("s-exited").unwrap().last_seq;

    // Live idle Antigravity session
    let mut rx_live = live(&hub, "s-live", SessionMode::Structured, SessionStatus::Idle, 77777);
    {
        let rt = hub.get("s-live").unwrap();
        let mut i = rt.info.lock().unwrap();
        i.tool = ToolKind::Antigravity;
        i.cwd = tmp.path().display().to_string();
        i.external_id = Some("ext-live".into());
        i.account_id = Some(acc_a.id.clone());
        i.account_label = Some(acc_a.label.clone());
        i.updated_at = 77777;
        hub.store.save_session(&i).unwrap();
    }
    hub.emit("s-live", 0, EventBody::UserMessage { text: "live task".into(), images: vec![], origin: None });
    hub.emit("s-live", 0, EventBody::TurnEnd { stop_reason: Some("end_turn".into()), model: None });
    {
        let rt = hub.get("s-live").unwrap();
        let mut i = rt.info.lock().unwrap();
        i.updated_at = 77777;
        hub.store.save_session(&i).unwrap();
    }

    // Trigger host-wide switch via on_host_account_activated (without touching host OS keyring in unit test)
    hub.on_host_account_activated(&AgentId::builtin("antigravity"), &acc_b.id, Some("host_active"));

    let exited_info = hub.info("s-exited").unwrap();
    assert_eq!(exited_info.account_id.as_deref(), Some(acc_b.id.as_str()));
    assert_eq!(exited_info.account_label.as_deref(), Some("Google B"));
    assert_eq!(exited_info.external_id, None);
    assert_eq!(exited_info.updated_at, 55555);
    assert_eq!(exited_info.last_seq, exited_seq_before, "exited session must not get AccountSwitched event");
    assert!(test_pending_handoff(&hub, "s-exited").is_none(), "handoff must stay lazy before launch");

    let live_info = hub.info("s-live").unwrap();
    assert_eq!(live_info.account_id.as_deref(), Some(acc_b.id.as_str()));
    assert_eq!(live_info.updated_at, 77777);
    assert!(matches!(rx_live.try_recv(), Ok(AdapterCmd::Kill)));
    assert!(test_pending_handoff(&hub, "s-live").is_some());
    assert!(hub
        .backlog("s-live", 0)
        .unwrap()
        .iter()
        .any(|e| matches!(&e.body, EventBody::AccountSwitched { reason, .. } if reason == "host_active")));

    // Deleting acc_b falls back to acc_a via on_account_deleted: still silent on exited session
    accounts.delete(&AgentId::builtin("antigravity"), &acc_b.id).unwrap();
    hub.on_account_deleted(&AgentId::builtin("antigravity"), &acc_b.id);
    let exited_after_del = hub.info("s-exited").unwrap();
    assert_eq!(exited_after_del.account_id.as_deref(), Some(acc_a.id.as_str()));
    assert_eq!(exited_after_del.updated_at, 55555);
    assert_eq!(exited_after_del.last_seq, exited_seq_before);

    // Next launch via spec_for lazily builds <yi-account-handoff>
    let _spec = hub.spec_for(&exited_after_del, false, 120, 32).unwrap();
    let handoff = test_pending_handoff(&hub, "s-exited").expect("spec_for must build lazy account handoff");
    assert!(handoff.contains("<yi-account-handoff>"), "{handoff}");
    assert!(handoff.contains("old user task"), "{handoff}");

    // After /clear (no user messages), spec_for must NOT build a handoff
    hub.clear("s-exited").await.unwrap();
    let cleared_info = hub.info("s-exited").unwrap();
    let _spec_cleared = hub.spec_for(&cleared_info, false, 120, 32).unwrap();
    assert!(test_pending_handoff(&hub, "s-exited").is_none());
}

#[test]
fn restore_repairs_updated_at_polluted_by_account_switched() {
    let store = Store::open_memory().unwrap();
    let switch = EventBody::AccountSwitched {
        from_id: Some("a1".into()),
        from_label: Some("A".into()),
        to_id: "a2".into(),
        to_label: "B".into(),
        reason: "host_active".into(),
        context_carried: "summary_injected".into(),
    };

    let mut base = SessionInfo {
        id: String::new(),
        agent: None,
        tool: ToolKind::Antigravity,
        mode: SessionMode::Structured,
        cwd: "/tmp".into(),
        title: "t".into(),
        title_auto: false,
        status: SessionStatus::Exited,
        external_id: None,
        created_at: 100,
        updated_at: 0,
        last_process_error_at: None,
        last_seq: 0,
        pending_permissions: 0,
        usage: Usage::default(),
        model: None,
        command: None,
        context_percent: None,
        permission_mode: None,
        effort: None,
        model_config_options: vec![],
        model_config_pending: false,
        pinned: false,
        parent_id: None,
        workspace_dir: None,
        side_chat: false,
        synced_users: None,
        auto_resume: None,
        auto_resume_paused: None,
        limit_hits: 0,
        computer_use: false,
        browser_use: false,
        browser_profile_id: None,
        pending: None,
        turn: None,
        bot: None,
        client_mcp: vec![],
        append_system_prompt: None,
        account_id: None,
        account_label: None,
        checkpoints: vec![],
        review: None,
        collab: None,
        worktree: None,
        queued: vec![],
        queue_paused: None,
        restart_interrupted: false,
        background_tasks: vec![],
        browser: None,
        acp_agent_id: None,
        acp_agent_name: None,
        ai_dispatched: false,
        user_taken_over: false,
        active_schedule_count: 0,
        schedule_count: Some(0),
    };

    // 1) Polluted exited session with prior turn
    let mut s1 = base.clone();
    s1.id = "s-polluted".into();
    s1.created_at = 500;
    s1.updated_at = 9000;
    s1.last_seq = 3;
    store.save_session(&s1).unwrap();
    store
        .append_event(
            "s-polluted",
            &Event {
                seq: 1,
                ts: 1500,
                body: EventBody::TurnEnd { stop_reason: Some("end_turn".into()), model: None },
            },
        )
        .unwrap();
    store
        .append_event(
            "s-polluted",
            &Event { seq: 2, ts: 2500, body: EventBody::Status { status: SessionStatus::Exited, message: None, detail: None } },
        )
        .unwrap();
    store.append_event("s-polluted", &Event { seq: 3, ts: 9000, body: switch.clone() }).unwrap();

    // 2) Polluted exited session with zero prior real events -> falls back to created_at
    let mut s2 = base.clone();
    s2.id = "s-empty".into();
    s2.created_at = 400;
    s2.updated_at = 9000;
    s2.last_seq = 1;
    store.save_session(&s2).unwrap();
    store.append_event("s-empty", &Event { seq: 1, ts: 9000, body: switch.clone() }).unwrap();

    // 3) Mid-history AccountSwitched followed by newer TurnEnd -> untouched
    base.id = "s-clean".into();
    base.created_at = 300;
    base.updated_at = 8000;
    base.last_seq = 2;
    store.save_session(&base).unwrap();
    store.append_event("s-clean", &Event { seq: 1, ts: 1000, body: switch }).unwrap();
    store
        .append_event(
            "s-clean",
            &Event {
                seq: 2,
                ts: 8000,
                body: EventBody::TurnEnd { stop_reason: Some("end_turn".into()), model: None },
            },
        )
        .unwrap();

    let hub = Hub::new(store, DaemonSettings::default());
    assert_eq!(hub.info("s-polluted").unwrap().updated_at, 1500);
    assert_eq!(hub.info("s-empty").unwrap().updated_at, 400);
    assert_eq!(hub.info("s-clean").unwrap().updated_at, 8000);

    let persisted = hub.store.load_sessions().unwrap();
    let by_id: HashMap<String, SessionInfo> = persisted.into_iter().map(|s| (s.id.clone(), s)).collect();
    assert_eq!(by_id["s-polluted"].updated_at, 1500);
    assert_eq!(by_id["s-empty"].updated_at, 400);
    assert_eq!(by_id["s-clean"].updated_at, 8000);
}

#[test]
fn review_side_chat_skips_parent_context_allows_perm_switch_and_tags_notify() {
    let hub = Hub::new(crate::store::Store::open_memory().unwrap(), DaemonSettings::default());
    let _parent_rx = live(&hub, "parent", SessionMode::Structured, SessionStatus::Idle, 1);
    let _rev_rx = live(&hub, "rev-1", SessionMode::Structured, SessionStatus::Idle, 2);
    {
        let prt = hub.get("parent").unwrap();
        let mut pinfo = prt.info.lock().unwrap();
        pinfo.tool = ToolKind::Claude;
        pinfo.external_id = Some("claude-parent".into());
        hub.store.save_session(&pinfo).unwrap();

        let rrt = hub.get("rev-1").unwrap();
        let mut rinfo = rrt.info.lock().unwrap();
        rinfo.tool = ToolKind::Antigravity;
        rinfo.parent_id = Some("parent".into());
        rinfo.side_chat = true;
        rinfo.external_id = None;
        rinfo.permission_mode = Some("plan".into());
        rinfo.review = Some(yi_proto::ReviewMeta {
            scope: "uncommitted".into(),
            included_files: vec!["src/lib.rs".into()],
            ..Default::default()
        });
        hub.store.save_session(&rinfo).unwrap();
    }

    // Review side chats must NOT fork parent session
    let rev_info = hub.info("rev-1").unwrap();
    assert!(hub.can_native_fork_side(&rev_info).is_none());

    // Review sessions share normal permission mode switching
    hub.set_permission_mode("rev-1", "acceptEdits").unwrap();
    assert_eq!(hub.info("rev-1").unwrap().permission_mode.as_deref(), Some("acceptEdits"));
    hub.set_permission_mode("rev-1", "default").unwrap();
    assert_eq!(hub.info("rev-1").unwrap().permission_mode.as_deref(), Some("default"));
    // Unsupported mode still rejected
    assert!(hub.set_permission_mode("rev-1", "bogus").is_err());

    // Notifications carry parentId, sideChat, and review flags
    let mut rx = hub.bus.subscribe();
    hub.emit(
        "rev-1",
        0,
        EventBody::TurnEnd {
            stop_reason: Some("end_turn".into()),
            model: None,
        },
    );
    let mut saw_notify = false;
    while let Ok(msg) = rx.try_recv() {
        if msg.method == yi_proto::methods::EV_NOTIFY {
            assert_eq!(msg.params["parentId"], "parent");
            assert_eq!(msg.params["sideChat"], true);
            assert_eq!(msg.params["review"], true);
            saw_notify = true;
        }
    }
    assert!(saw_notify, "expected EV_NOTIFY with review=true");
}

#[tokio::test]
async fn child_sessions_inherit_parent_permission_mode_and_block_elevation() {
    let hub = Hub::new(crate::store::Store::open_memory().unwrap(), DaemonSettings::default());
    let aid = |s: &str| AgentId::try_new(s).unwrap();

    // 1. Unified inheritance & cross-agent fallback
    assert_eq!(
        hub.inherit_permission_mode_for(&aid("antigravity"), SessionMode::Structured, Some("bypass")),
        "bypass"
    );
    assert_eq!(
        hub.inherit_permission_mode_for(&aid("codex"), SessionMode::Structured, Some("auto")),
        "auto"
    );
    assert_eq!(
        hub.inherit_permission_mode_for(&aid("cursor"), SessionMode::Structured, Some("auto")),
        "default"
    );
    assert_eq!(
        hub.inherit_permission_mode_for(&aid("qoder"), SessionMode::Structured, Some("plan")),
        "default"
    );
    assert_eq!(
        hub.inherit_permission_mode_for(&aid("claude"), SessionMode::Structured, None),
        "default"
    );

    // 2. AI child spawn permission validation: allows <= caller, rejects elevation / unsupported / unknown
    let _rx = live(&hub, "p-def", SessionMode::Structured, SessionStatus::Idle, 1);
    let _rx2 = live(&hub, "p-byp", SessionMode::Structured, SessionStatus::Idle, 2);
    {
        let rt = hub.get("p-def").unwrap();
        let mut i = rt.info.lock().unwrap();
        i.permission_mode = Some("default".into());
        hub.store.save_session(&i).unwrap();
    }
    {
        let rt = hub.get("p-byp").unwrap();
        let mut i = rt.info.lock().unwrap();
        i.permission_mode = Some("bypass".into());
        hub.store.save_session(&i).unwrap();
    }
    let def_caller = hub.info("p-def").unwrap();
    let byp_caller = hub.info("p-byp").unwrap();

    let def_perm = def_caller.permission_mode.as_deref().unwrap_or("default");
    let byp_perm = byp_caller.permission_mode.as_deref().unwrap_or("default");

    assert_eq!(
        crate::console_mcp::domains::session::validate_child_permission_mode(&hub, def_perm, Some(&aid("antigravity")), None).unwrap(),
        None
    );
    assert_eq!(
        crate::console_mcp::domains::session::validate_child_permission_mode(&hub, def_perm, Some(&aid("antigravity")), Some("plan")).unwrap(),
        Some("plan".into())
    );
    assert!(
        crate::console_mcp::domains::session::validate_child_permission_mode(&hub, def_perm, Some(&aid("antigravity")), Some("bypass")).is_err()
    );
    assert_eq!(
        crate::console_mcp::domains::session::validate_child_permission_mode(&hub, byp_perm, Some(&aid("antigravity")), Some("bypass")).unwrap(),
        Some("bypass".into())
    );
    assert!(
        crate::console_mcp::domains::session::validate_child_permission_mode(&hub, byp_perm, Some(&aid("cursor")), Some("auto")).is_err()
    );
    assert!(
        crate::console_mcp::domains::session::validate_child_permission_mode(&hub, byp_perm, Some(&aid("claude")), Some("unknown")).is_err()
    );

    // 3. yi_console role boundary remains enforced for review side chats even in bypass mode
    let _rev_rx = live(&hub, "rev-byp", SessionMode::Structured, SessionStatus::Idle, 3);
    {
        let rt = hub.get("rev-byp").unwrap();
        let mut r = rt.info.lock().unwrap();
        r.parent_id = Some("p-byp".into());
        r.side_chat = true;
        r.permission_mode = Some("bypass".into());
        r.review = Some(yi_proto::ReviewMeta {
            scope: "uncommitted".into(),
            ..Default::default()
        });
        hub.store.save_session(&r).unwrap();
    }
    let rev_caller = hub.info("rev-byp").unwrap();
    let settings = DaemonSettings::default();
    let (_, diff_act) = crate::console_mcp::CONSOLE_SPEC.find_action(None, "review.diff").unwrap();
    let (_, start_act) = crate::console_mcp::CONSOLE_SPEC.find_action(None, "review.start").unwrap();
    let (_, wt_act) = crate::console_mcp::CONSOLE_SPEC.find_action(None, "worktree.enter").unwrap();
    let rev_ctx = crate::capabilities::CallerContext::from_session(
        rev_caller.clone(),
        std::path::PathBuf::from(&rev_caller.cwd),
        false,
        "test-rev".into(),
    );
    assert!(crate::capabilities::policy::action_allowed(&hub, &rev_ctx, &settings, "review", diff_act).is_ok());
    assert!(crate::capabilities::policy::action_allowed(&hub, &rev_ctx, &settings, "review", start_act).is_err());
    assert!(crate::capabilities::policy::action_allowed(&hub, &rev_ctx, &settings, "worktree", wt_act).is_err());

    // 4. yi_guide context reports `isReview: true` and actual `permissionMode` (never stale `readOnlyReview`)
    let td = tempfile::tempdir().unwrap();
    let cmcp = crate::console_mcp::ConsoleMcp::new(td.path().join("tickets"));
    cmcp.ensure_session("rev-byp", td.path(), false).unwrap();
    let ticket_json: Value = serde_json::from_slice(
        &std::fs::read(td.path().join("tickets").join("rev-byp.json")).unwrap(),
    )
    .unwrap();
    let tok = ticket_json["ticket"].as_str().unwrap();
    let guide = cmcp
        .mcp(
            &hub,
            "rev-byp",
            tok,
            json!({"method": "tools/call", "params": {"name": "yi_guide", "arguments": {}}}),
        )
        .await
        .unwrap();
    let ctx = &guide["structuredContent"]["context"];
    assert_eq!(ctx["isReview"], true, "{guide}");
    assert_eq!(ctx["permissionMode"], "bypass", "{guide}");
    assert!(ctx.get("readOnlyReview").is_none(), "readOnlyReview must not be emitted: {guide}");
}

#[tokio::test]
async fn session_worktree_enter_attach_and_safe_delete_cleanup() {
    let d = tempfile::tempdir().unwrap();
    let wt_root = d.path().join("worktrees");
    let repo = d.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let run = |dir: &Path, a: &[&str]| {
        let st = std::process::Command::new("git")
            .args(a)
            .current_dir(dir)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .status()
            .unwrap();
        assert!(st.success(), "{a:?}");
    };
    run(&repo, &["init", "-q", "-b", "main"]);
    run(&repo, &["config", "user.email", "t@t"]);
    run(&repo, &["config", "user.name", "t"]);
    run(&repo, &["config", "core.autocrlf", "false"]);
    std::fs::write(repo.join("app.txt"), "base\n").unwrap();
    run(&repo, &["add", "."]);
    run(&repo, &["commit", "-qm", "init"]);

    let settings = DaemonSettings {
        worktree_root: Some(wt_root.to_string_lossy().to_string()),
        ..Default::default()
    };
    let hub = Hub::new(Store::open_memory().unwrap(), settings);

    // 1. Busy session refuses enter_worktree; idle session migrates in place
    let sid1 = "11111111-1111-1111-1111-111111111111";
    let _rx1 = live(&hub, sid1, SessionMode::Structured, SessionStatus::Idle, 1);
    {
        let rt = hub.get(sid1).unwrap();
        let mut info = rt.info.lock().unwrap();
        info.cwd = repo.to_string_lossy().to_string();
        info.title = "Fix limit switch".into();
        hub.store.save_session(&info).unwrap();
    }
    hub.emit(sid1, 0, EventBody::UserMessage { text: "Investigate bug".into(), images: vec![], origin: None });
    hub.emit(sid1, 0, EventBody::AssistantText { id: "a1".into(), text: "Found cause in app.txt".into() });
    assert!(hub.enter_worktree(sid1, None, None, None).is_err());
    hub.emit(sid1, 0, EventBody::TurnEnd { stop_reason: Some("end_turn".into()), model: None });

    let migrated = hub.enter_worktree(sid1, Some("dirty-wt"), None, None).unwrap();
    let wt1 = migrated.worktree.clone().expect("worktree metadata must be attached");
    assert_eq!(wt1.branch, "tmp/dirty-wt");
    assert!(Path::new(&migrated.cwd).starts_with(&wt_root));
    assert!(migrated.external_id.is_none());
    assert!(test_pending_handoff(&hub, sid1).is_some_and(|h| h.contains("<yi-workspace-handoff>")));

    // Editing inside the worktree must preserve directory & branch when session is deleted
    std::fs::write(Path::new(&migrated.cwd).join("app.txt"), "fixed\n").unwrap();
    assert_eq!(std::fs::read_to_string(repo.join("app.txt")).unwrap(), "base\n");
    hub.delete(sid1).unwrap();
    assert!(Path::new(&migrated.cwd).exists(), "dirty worktree must be preserved on session delete");

    // 2. Clean 0-ahead managed worktree is automatically removed (including its yi/* branch) on session delete
    let sid2 = "22222222-2222-2222-2222-222222222222";
    let _rx2 = live(&hub, sid2, SessionMode::Structured, SessionStatus::Idle, 1);
    hub.get(sid2).unwrap().info.lock().unwrap().cwd = repo.to_string_lossy().to_string();
    let wt2 = hub.enter_worktree(sid2, Some("clean-del"), None, None).unwrap();
    let branch2 = wt2.worktree.as_ref().unwrap().branch.clone();
    assert!(Path::new(&wt2.cwd).exists());
    hub.delete(sid2).unwrap();
    assert!(!Path::new(&wt2.cwd).exists(), "clean worktree dir must be removed on delete");
    let br_check = std::process::Command::new("git")
        .args(["branch", "--list", &branch2])
        .current_dir(&repo)
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&br_check.stdout).trim().is_empty(), "empty worktree branch must be deleted");

    // 3. Attaching an existing external worktree detects metadata, and deleting the session never removes it
    let ext_wt = d.path().join("external-wt");
    run(&repo, &["worktree", "add", "-qb", "feat/external", &ext_wt.to_string_lossy(), "main"]);
    let sid3 = "33333333-3333-3333-3333-333333333333";
    let _rx3 = live(&hub, sid3, SessionMode::Structured, SessionStatus::Idle, 1);
    let det = crate::gitops::detect_existing_worktree(&ext_wt.to_string_lossy()).unwrap();
    assert_eq!(det.branch, "feat/external");
    {
        let rt3 = hub.get(sid3).unwrap();
        let mut info = rt3.info.lock().unwrap();
        info.cwd = ext_wt.to_string_lossy().to_string();
        info.worktree = Some(det);
    }
    hub.delete(sid3).unwrap();
    assert!(ext_wt.exists(), "external worktree outside wt_root must never be deleted");
}

#[tokio::test]
async fn concurrent_shared_cwd_checkpoints_do_not_contaminate() {
    let d = tempfile::tempdir().unwrap();
    let repo = d.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let run = |a: &[&str]| {
        let st = std::process::Command::new("git")
            .args(a)
            .current_dir(&repo)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .status()
            .unwrap();
        assert!(st.success(), "{a:?}");
    };
    run(&["init", "-q", "-b", "main"]);
    run(&["config", "user.email", "t@t"]);
    run(&["config", "user.name", "t"]);
    run(&["config", "core.autocrlf", "false"]);
    std::fs::write(repo.join("a.txt"), "a0\n").unwrap();
    std::fs::write(repo.join("b.txt"), "b0\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "init"]);
    let cwd = repo.to_string_lossy().to_string();

    let hub = Hub::new(Store::open_memory().unwrap(), DaemonSettings::default());
    let sid_a = "aaaaaaaa-0000-0000-0000-000000000001";
    let sid_b = "bbbbbbbb-0000-0000-0000-000000000002";
    let mut rx_a = live(&hub, sid_a, SessionMode::Structured, SessionStatus::Idle, 1);
    let mut rx_b = live(&hub, sid_b, SessionMode::Structured, SessionStatus::Idle, 1);
    hub.get(sid_a).unwrap().info.lock().unwrap().cwd = cwd.clone();
    hub.get(sid_b).unwrap().info.lock().unwrap().cwd = cwd.clone();

    // Session A starts turn 1 alone; while A is running, Session B starts and finishes editing b.txt
    hub.send(sid_a, "Edit a.txt", vec![], false, None).unwrap();
    assert!(matches!(rx_a.try_recv(), Ok(AdapterCmd::Send(_))));
    hub.emit(sid_a, 0, EventBody::ToolCall {
        id: "ta".into(),
        name: "Edit".into(),
        title: "a.txt".into(),
        input: json!({}),
        diffs: vec![FileDiff { path: "a.txt".into(), old_text: None, new_text: None, unified: None }],
    });
    std::fs::write(repo.join("a.txt"), "a1\n").unwrap();

    hub.send(sid_b, "Edit b.txt", vec![], false, None).unwrap();
    assert!(matches!(rx_b.try_recv(), Ok(AdapterCmd::Send(_))));
    hub.emit(sid_b, 0, EventBody::ToolCall {
        id: "tb".into(),
        name: "Edit".into(),
        title: "b.txt".into(),
        input: json!({}),
        diffs: vec![FileDiff { path: "b.txt".into(), old_text: None, new_text: None, unified: None }],
    });
    std::fs::write(repo.join("b.txt"), "b1\n").unwrap();
    hub.emit(sid_b, 0, EventBody::TurnEnd { stop_reason: Some("end_turn".into()), model: None });

    // Session A finishes AFTER Session B has already ended
    hub.emit(sid_a, 0, EventBody::TurnEnd { stop_reason: Some("end_turn".into()), model: None });

    let info_a = hub.info(sid_a).unwrap();
    let info_b = hub.info(sid_b).unwrap();
    assert_eq!(info_a.checkpoints.len(), 1);
    assert_eq!(info_b.checkpoints.len(), 1);
    assert_eq!(info_a.checkpoints[0].files_changed, 1);
    assert_eq!(info_a.checkpoints[0].paths, vec!["a.txt".to_string()]);
    assert_eq!(info_b.checkpoints[0].files_changed, 1);
    assert_eq!(info_b.checkpoints[0].paths, vec!["b.txt".to_string()]);
}

#[tokio::test]
async fn worktree_rename_sync_prefix_and_auto_rename() {
    let d = tempfile::tempdir().unwrap();
    let wt_root = d.path().join("worktrees");
    let repo = d.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let run = |dir: &Path, a: &[&str]| {
        let st = std::process::Command::new("git")
            .args(a)
            .current_dir(dir)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .status()
            .unwrap();
        assert!(st.success(), "{a:?}");
    };
    run(&repo, &["init", "-q", "-b", "main"]);
    run(&repo, &["config", "user.email", "t@t"]);
    run(&repo, &["config", "user.name", "t"]);
    run(&repo, &["config", "core.autocrlf", "false"]);
    std::fs::write(repo.join("app.txt"), "base\n").unwrap();
    run(&repo, &["add", "."]);
    run(&repo, &["commit", "-qm", "init"]);

    let settings = DaemonSettings {
        worktree_root: Some(wt_root.to_string_lossy().to_string()),
        worktree_auto_rename: Some(true),
        ..Default::default()
    };
    let hub = Hub::new(Store::open_memory().unwrap(), settings);

    // 1. Live rename via rename_worktree_branch keeps directory intact and updates all sharing sessions
    let sid1 = "44444444-4444-4444-4444-444444444444";
    let _rx1 = live(&hub, sid1, SessionMode::Structured, SessionStatus::Idle, 1);
    hub.get(sid1).unwrap().info.lock().unwrap().cwd = repo.to_string_lossy().to_string();
    let wt_info = hub.enter_worktree(sid1, None, None, None).unwrap();
    let orig_dir = wt_info.cwd.clone();
    let orig_branch = wt_info.worktree.as_ref().unwrap().branch.clone();
    assert!(orig_branch.starts_with("tmp/"), "{orig_branch}");
    assert!(wt_info.worktree.as_ref().unwrap().temporary_branch);

    let sid2 = "55555555-5555-5555-5555-555555555555";
    let _rx2 = live(&hub, sid2, SessionMode::Structured, SessionStatus::Idle, 1);
    {
        let rt2 = hub.get(sid2).unwrap();
        let mut info2 = rt2.info.lock().unwrap();
        info2.cwd = orig_dir.clone();
        info2.worktree = crate::gitops::detect_existing_worktree(&orig_dir);
        hub.store.save_session(&info2).unwrap();
    }

    let renamed = hub.rename_worktree_branch(sid1, "feat/custom-live").unwrap();
    assert_eq!(renamed.cwd, orig_dir);
    assert_eq!(renamed.worktree.as_ref().unwrap().branch, "feat/custom-live");
    assert!(!renamed.worktree.as_ref().unwrap().temporary_branch);
    assert_eq!(
        hub.info(sid2).unwrap().worktree.as_ref().unwrap().branch,
        "feat/custom-live"
    );

    // 2. Passive sync reconciles external `git branch -m`
    run(Path::new(&orig_dir), &["branch", "-m", "feat/external-cli"]);
    hub.sync_worktree_branch_for_cwd(&orig_dir, "feat/external-cli");
    assert_eq!(
        hub.info(sid1).unwrap().worktree.as_ref().unwrap().branch,
        "feat/external-cli"
    );
    assert_eq!(
        hub.info(sid2).unwrap().worktree.as_ref().unwrap().branch,
        "feat/external-cli"
    );

    // 2b. Batch sync reconciles drifted sessions while leaving non-worktree / unmatched sessions untouched
    let sid_plain = "55555555-5555-5555-5555-555555555556";
    let _rx_plain = live(&hub, sid_plain, SessionMode::Structured, SessionStatus::Idle, 1);
    hub.get(sid_plain).unwrap().info.lock().unwrap().cwd = repo.to_string_lossy().to_string();
    run(Path::new(&orig_dir), &["branch", "-m", "feat/batch-synced"]);
    hub.sync_worktree_branches_batch(&[
        (repo.to_string_lossy().to_string(), "main".to_string()),
        (orig_dir.clone(), "feat/batch-synced".to_string()),
    ]);
    assert_eq!(
        hub.info(sid1).unwrap().worktree.as_ref().unwrap().branch,
        "feat/batch-synced"
    );
    assert_eq!(
        hub.info(sid2).unwrap().worktree.as_ref().unwrap().branch,
        "feat/batch-synced"
    );
    assert!(hub.info(sid_plain).unwrap().worktree.is_none());

    // 2c. Generation-guarded passive sync drops stale snapshots after renames and re-verifies on-disk branch
    let stale_gen = hub.worktree_sync_gen();
    let stale_pairs = vec![(orig_dir.clone(), "feat/batch-synced".to_string())];
    hub.rename_worktree_branch(sid1, "feat/post-rename").unwrap();
    hub.sync_worktree_branches_batch_if_fresh(&stale_pairs, stale_gen);
    assert_eq!(
        hub.info(sid1).unwrap().worktree.as_ref().unwrap().branch,
        "feat/post-rename"
    );
    assert_eq!(
        hub.info(sid2).unwrap().worktree.as_ref().unwrap().branch,
        "feat/post-rename"
    );

    run(Path::new(&orig_dir), &["branch", "-m", "feat/ext-live"]);
    let gen_now = hub.worktree_sync_gen();
    hub.sync_worktree_branches_batch_if_fresh(
        &[(orig_dir.clone(), "feat/outdated-guess".to_string())],
        gen_now,
    );
    assert_eq!(
        hub.info(sid1).unwrap().worktree.as_ref().unwrap().branch,
        "feat/ext-live"
    );
    assert_eq!(
        hub.info(sid2).unwrap().worktree.as_ref().unwrap().branch,
        "feat/ext-live"
    );

    // 3. Auto-rename skips manually renamed (non-temporary) branches and preserves semantic prefixes directly
    assert!(!hub.apply_auto_worktree_branch(sid1, "fix/should-skip").unwrap());
    let sid3 = "66666666-6666-6666-6666-666666666666";
    let _rx3 = live(&hub, sid3, SessionMode::Structured, SessionStatus::Idle, 1);
    hub.get(sid3).unwrap().info.lock().unwrap().cwd = repo.to_string_lossy().to_string();
    let wt3 = hub.enter_worktree(sid3, None, None, None).unwrap();
    let wt3_branch = wt3.worktree.as_ref().unwrap().branch.clone();
    assert!(wt3_branch.starts_with("tmp/"), "{wt3_branch}");
    assert!(wt3.worktree.as_ref().unwrap().temporary_branch);
    assert!(hub.apply_auto_worktree_branch(sid3, "fix/review-panel").unwrap());
    let wt3_after = hub.info(sid3).unwrap();
    assert_eq!(wt3_after.worktree.as_ref().unwrap().branch, "fix/review-panel");
    assert!(!wt3_after.worktree.as_ref().unwrap().temporary_branch);

    // 4. Auto-rename skips branches that already have a remote upstream (pushed)
    let remote = d.path().join("remote.git");
    run(d.path(), &["init", "--bare", "-q", &remote.to_string_lossy()]);
    run(&repo, &["remote", "add", "origin", &remote.to_string_lossy()]);
    let sid4 = "77777777-7777-7777-7777-777777777777";
    let _rx4 = live(&hub, sid4, SessionMode::Structured, SessionStatus::Idle, 1);
    hub.get(sid4).unwrap().info.lock().unwrap().cwd = repo.to_string_lossy().to_string();
    let wt4 = hub.enter_worktree(sid4, None, None, None).unwrap();
    let wt4_branch = wt4.worktree.as_ref().unwrap().branch.clone();
    run(Path::new(&wt4.cwd), &["push", "-qu", "origin", &wt4_branch]);
    assert!(!hub.apply_auto_worktree_branch(sid4, "fix/should-not-rename-pushed").unwrap());
    assert_eq!(hub.info(sid4).unwrap().worktree.as_ref().unwrap().branch, wt4_branch);
}

#[test]
fn session_domain_mcp_rename_worktree_naming_modes_and_short_id_compat() {
    let d = tempfile::tempdir().unwrap();
    let wt_root = d.path().join("worktrees");
    let repo = d.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let run = |dir: &Path, a: &[&str]| {
        let st = std::process::Command::new("git")
            .args(a)
            .current_dir(dir)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .status()
            .unwrap();
        assert!(st.success(), "{a:?}");
    };
    run(&repo, &["init", "-q", "-b", "main"]);
    run(&repo, &["config", "user.email", "t@t"]);
    run(&repo, &["config", "user.name", "t"]);
    std::fs::write(repo.join("base.txt"), "base\n").unwrap();
    run(&repo, &["add", "."]);
    run(&repo, &["commit", "-qm", "init"]);

    let settings = DaemonSettings {
        worktree_root: Some(wt_root.to_string_lossy().to_string()),
        ..Default::default()
    };
    let hub = Hub::new(Store::open_memory().unwrap(), settings);

    let tmp_tickets = tempfile::tempdir().unwrap();
    let smcp = crate::session_mcp::SessionMcp::new(tmp_tickets.path().to_path_buf());
    let ticket_of = |sid: &str| {
        smcp.ensure_session(sid).unwrap();
        let v: Value = serde_json::from_slice(&std::fs::read(tmp_tickets.path().join(format!("{sid}.json"))).unwrap()).unwrap();
        v["ticket"].as_str().unwrap().to_string()
    };

    // 1) tools/list exposes exactly the 2 domain tools: session_guide + session_call
    let sid1 = "11111111-1111-1111-1111-111111111111";
    let _rx1 = live(&hub, sid1, SessionMode::Structured, SessionStatus::Idle, 1);
    hub.get(sid1).unwrap().info.lock().unwrap().cwd = repo.to_string_lossy().to_string();
    let wt1 = hub.enter_worktree(sid1, None, None, None).unwrap();
    let wt1_dir = wt1.cwd.clone();
    let wt1_init_branch = wt1.worktree.as_ref().unwrap().branch.clone();
    assert!(wt1_init_branch.starts_with("tmp/"), "{wt1_init_branch}");
    assert!(wt1.worktree.as_ref().unwrap().temporary_branch);

    let t1 = ticket_of(sid1);
    let listed = smcp.mcp(&hub, sid1, &t1, json!({"method": "tools/list"})).unwrap();
    let tool_names: Vec<&str> = listed["tools"].as_array().unwrap().iter().filter_map(|t| t["name"].as_str()).collect();
    assert_eq!(tool_names, vec!["session_guide", "session_call"]);

    // session_guide lists read, list_related, and rename
    let guide = smcp.mcp(&hub, sid1, &t1, json!({"method": "tools/call", "params": {"name": "session_guide", "arguments": {}}})).unwrap();
    let guide_actions: Vec<&str> = guide["structuredContent"]["actions"].as_array().unwrap().iter().filter_map(|a| a["name"].as_str()).collect();
    assert_eq!(guide_actions, vec!["read", "list_related", "rename"]);

    // session_call(rename) updates both title and managed worktree branch (preserving semantic prefix), keeping directory intact
    let renamed = smcp.mcp(&hub, sid1, &t1, json!({
        "method": "tools/call",
        "params": {
            "name": "session_call",
            "arguments": {"action": "rename", "args": {"title": "排查 Worktree 命名规则", "branchSlug": "feat/inspect-worktree-naming"}}
        }
    })).unwrap();
    assert_eq!(renamed["isError"], false);
    assert_eq!(renamed["structuredContent"]["title"], "排查 Worktree 命名规则");
    assert_eq!(renamed["structuredContent"]["branch"], "feat/inspect-worktree-naming");
    assert_eq!(renamed["structuredContent"]["branchChanged"], true);

    let info1 = hub.info(sid1).unwrap();
    assert_eq!(info1.cwd, wt1_dir);
    assert_eq!(info1.title, "排查 Worktree 命名规则");
    assert_eq!(info1.worktree.as_ref().unwrap().branch, "feat/inspect-worktree-naming");
    assert!(!info1.worktree.as_ref().unwrap().temporary_branch);

    // session_call(list_related) works through the domain router
    let rel = smcp.mcp(&hub, sid1, &t1, json!({"method": "tools/call", "params": {"name": "session_call", "arguments": {"action": "list_related"}}})).unwrap();
    assert_eq!(rel["isError"], false);
    assert!(rel["structuredContent"]["sessions"].as_array().unwrap().iter().any(|r| r["sessionId"] == sid1));

    // 2) allow_ai_session_rename = false hides rename in guide and blocks it in session_call
    {
        hub.settings.write().unwrap().allow_ai_session_rename = Some(false);
    }
    let guide_off = smcp.mcp(&hub, sid1, &t1, json!({"method": "tools/call", "params": {"name": "session_guide", "arguments": {}}})).unwrap();
    let actions_off: Vec<&str> = guide_off["structuredContent"]["actions"].as_array().unwrap().iter().filter_map(|a| a["name"].as_str()).collect();
    assert_eq!(actions_off, vec!["read", "list_related"]);
    let blocked = smcp.mcp(&hub, sid1, &t1, json!({
        "method": "tools/call",
        "params": {"name": "session_call", "arguments": {"action": "rename", "args": {"title": "nope"}}}
    })).unwrap();
    assert_eq!(blocked["isError"], true);
    {
        hub.settings.write().unwrap().allow_ai_session_rename = Some(true);
    }

    // 3) Read-only review side chat cannot see or call rename
    let sid_rev = "22222222-2222-2222-2222-222222222222";
    let _rx_rev = live(&hub, sid_rev, SessionMode::Structured, SessionStatus::Idle, 1);
    {
        let rt = hub.get(sid_rev).unwrap();
        let mut info = rt.info.lock().unwrap();
        info.parent_id = Some(sid1.into());
        info.side_chat = true;
        info.review = Some(ReviewMeta {
            scope: "uncommitted".into(),
            uncommitted_filter: None,
            base: None,
            target: None,
            include_uncommitted: None,
            merge_base: None,
            base_rev: None,
            end_rev: None,
            commits: vec![],
            contiguous: Some(true),
            range_expr: None,
            scope_label: Some("Uncommitted".into()),
            included_files: vec![],
            excluded_files: vec![],
            total_files_count: Some(0),
        });
        hub.store.save_session(&info).unwrap();
    }
    let t_rev = ticket_of(sid_rev);
    let guide_rev = smcp.mcp(&hub, sid_rev, &t_rev, json!({"method": "tools/call", "params": {"name": "session_guide", "arguments": {}}})).unwrap();
    let actions_rev: Vec<&str> = guide_rev["structuredContent"]["actions"].as_array().unwrap().iter().filter_map(|a| a["name"].as_str()).collect();
    assert_eq!(actions_rev, vec!["read", "list_related"]);
    let blocked_rev = smcp.mcp(&hub, sid_rev, &t_rev, json!({
        "method": "tools/call",
        "params": {"name": "session_call", "arguments": {"action": "rename", "args": {"title": "nope"}}}
    })).unwrap();
    assert_eq!(blocked_rev["isError"], true);

    // 4) Main-directory session allows title update while safely skipping Git branch rename
    let sid_main = "33333333-3333-3333-3333-333333333333";
    let _rx_main = live(&hub, sid_main, SessionMode::Structured, SessionStatus::Idle, 1);
    hub.get(sid_main).unwrap().info.lock().unwrap().cwd = repo.to_string_lossy().to_string();
    let t_main = ticket_of(sid_main);
    let main_res = smcp.mcp(&hub, sid_main, &t_main, json!({
        "method": "tools/call",
        "params": {"name": "session_call", "arguments": {"action": "rename", "args": {"title": "Main repo task", "branchSlug": "should-skip"}}}
    })).unwrap();
    assert_eq!(main_res["isError"], false);
    assert_eq!(main_res["structuredContent"]["titleChanged"], true);
    assert_eq!(main_res["structuredContent"]["branchChanged"], false);
    assert!(main_res["structuredContent"]["branchSkippedReason"].as_str().is_some());
    // Branch-only rename on main-dir session is rejected
    let main_branch_only = smcp.mcp(&hub, sid_main, &t_main, json!({
        "method": "tools/call",
        "params": {"name": "session_call", "arguments": {"action": "rename", "args": {"branchSlug": "should-fail"}}}
    })).unwrap();
    assert_eq!(main_branch_only["isError"], true);

    // 5) Pushed branch refuses AI rename
    let remote = d.path().join("remote.git");
    run(d.path(), &["init", "--bare", "-q", &remote.to_string_lossy()]);
    run(&repo, &["remote", "add", "origin", &remote.to_string_lossy()]);
    run(Path::new(&wt1_dir), &["push", "-qu", "origin", "feat/inspect-worktree-naming"]);
    let pushed_err = smcp.mcp(&hub, sid1, &t1, json!({
        "method": "tools/call",
        "params": {"name": "session_call", "arguments": {"action": "rename", "args": {"branchSlug": "fix/overwrite-pushed"}}}
    })).unwrap();
    assert_eq!(pushed_err["isError"], true);

    // 6) WorktreeCodenameStyle::ShortId + WorktreeNamingMode::Off compatibility
    {
        let mut s = hub.settings.write().unwrap();
        s.worktree_codename_style = Some(WorktreeCodenameStyle::ShortId);
        s.worktree_naming_mode = Some(WorktreeNamingMode::Off);
    }
    let sid_compat = "abcdef12-3456-7890-abcd-ef1234567890";
    let _rx_c = live(&hub, sid_compat, SessionMode::Structured, SessionStatus::Idle, 1);
    hub.get(sid_compat).unwrap().info.lock().unwrap().cwd = repo.to_string_lossy().to_string();
    let wt_compat = hub.enter_worktree(sid_compat, None, None, None).unwrap();
    assert_eq!(wt_compat.worktree.as_ref().unwrap().branch, "tmp/s-abcdef12");
    assert!(!wt_compat.worktree.as_ref().unwrap().temporary_branch);

    // 7) Mcp mode with allow_ai_worktree_rename = false must not leave temporary_branch stuck true
    {
        let mut s = hub.settings.write().unwrap();
        s.worktree_codename_style = Some(WorktreeCodenameStyle::Nature);
        s.worktree_naming_mode = Some(WorktreeNamingMode::Mcp);
        s.allow_ai_worktree_rename = Some(false);
    }
    let sid_mcp_off = "44444444-4444-4444-4444-444444444444";
    let _rx_mo = live(&hub, sid_mcp_off, SessionMode::Structured, SessionStatus::Idle, 1);
    hub.get(sid_mcp_off).unwrap().info.lock().unwrap().cwd = repo.to_string_lossy().to_string();
    let wt_mcp_off = hub.enter_worktree(sid_mcp_off, None, None, None).unwrap();
    assert!(!wt_mcp_off.worktree.as_ref().unwrap().temporary_branch);

    // Re-enable AI rename for guard, atomicity, and naming-hint checks
    {
        let mut s = hub.settings.write().unwrap();
        s.worktree_naming_mode = Some(WorktreeNamingMode::Mcp);
        s.allow_ai_session_rename = Some(true);
        s.allow_ai_worktree_rename = Some(true);
    }

    // 8) Managed-branch ownership guard, expectedBranch/onlyIfTemporary guards, and atomic title+branch failure
    let sid_guard = "55555555-5555-5555-5555-555555555555";
    let _rx_g = live(&hub, sid_guard, SessionMode::Structured, SessionStatus::Idle, 1);
    hub.get(sid_guard).unwrap().info.lock().unwrap().cwd = repo.to_string_lossy().to_string();
    let wt_guard = hub.enter_worktree(sid_guard, None, None, None).unwrap();
    let wt_guard_dir = wt_guard.cwd.clone();
    let wt_guard_orig_branch = wt_guard.worktree.as_ref().unwrap().branch.clone();
    assert!(wt_guard.worktree.as_ref().unwrap().temporary_branch);
    let t_guard = ticket_of(sid_guard);

    // 8a) Failed exact branch rename (collision with `main`) must NOT half-commit the title
    hub.rename(sid_guard, "Original Title").unwrap();
    let collide_err = smcp.mcp(&hub, sid_guard, &t_guard, json!({
        "method": "tools/call",
        "params": {"name": "session_call", "arguments": {"action": "rename", "args": {"title": "Must Not Commit", "branch": "main"}}}
    })).unwrap();
    assert_eq!(collide_err["isError"], true);
    assert_eq!(hub.info(sid_guard).unwrap().title, "Original Title");
    assert_eq!(hub.info(sid_guard).unwrap().worktree.as_ref().unwrap().branch, wt_guard_orig_branch);

    // 8b) Switching git HEAD to another local branch inside the worktree blocks AI from renaming that switched branch
    run(Path::new(&wt_guard_dir), &["checkout", "-qb", "local-other"]);
    let switched_branch_only = smcp.mcp(&hub, sid_guard, &t_guard, json!({
        "method": "tools/call",
        "params": {"name": "session_call", "arguments": {"action": "rename", "args": {"branchSlug": "hijack-switched"}}}
    })).unwrap();
    assert_eq!(switched_branch_only["isError"], true);
    assert_eq!(crate::gitops::current_branch(Path::new(&wt_guard_dir)).as_deref(), Some("local-other"));

    let switched_with_title = smcp.mcp(&hub, sid_guard, &t_guard, json!({
        "method": "tools/call",
        "params": {"name": "session_call", "arguments": {"action": "rename", "args": {"title": "Updated Title Only", "branchSlug": "hijack-switched"}}}
    })).unwrap();
    assert_eq!(switched_with_title["isError"], false);
    assert_eq!(switched_with_title["structuredContent"]["titleChanged"], true);
    assert_eq!(switched_with_title["structuredContent"]["branchChanged"], false);
    assert!(switched_with_title["structuredContent"]["branchSkippedReason"].as_str().is_some());
    assert_eq!(crate::gitops::current_branch(Path::new(&wt_guard_dir)).as_deref(), Some("local-other"));

    // Switch back to the managed branch and manually rename it via UI (`rename_worktree_branch`), clearing temporary_branch
    run(Path::new(&wt_guard_dir), &["checkout", "-q", &wt_guard_orig_branch]);
    let manual = hub.rename_worktree_branch(sid_guard, "yi/manual-branch").unwrap();
    assert_eq!(manual.worktree.as_ref().unwrap().branch, "yi/manual-branch");
    assert!(!manual.worktree.as_ref().unwrap().temporary_branch);

    // 8c) First-turn guarded auto-naming (`expectedBranch` + `onlyIfTemporary`) skips without error and preserves manual rename
    let guarded_skip = smcp.mcp(&hub, sid_guard, &t_guard, json!({
        "method": "tools/call",
        "params": {"name": "session_call", "arguments": {"action": "rename", "args": {
            "branchSlug": "auto-overwrite",
            "expectedBranch": wt_guard_orig_branch,
            "onlyIfTemporary": true
        }}}
    })).unwrap();
    assert_eq!(guarded_skip["isError"], false);
    assert_eq!(guarded_skip["structuredContent"]["branchChanged"], false);
    assert!(guarded_skip["structuredContent"]["branchSkippedReason"].as_str().is_some());
    assert_eq!(hub.info(sid_guard).unwrap().worktree.as_ref().unwrap().branch, "yi/manual-branch");
    assert_eq!(crate::gitops::current_branch(Path::new(&wt_guard_dir)).as_deref(), Some("yi/manual-branch"));

    // 9) `<yi-session-naming>` splits `session.rename` & `worktree.rename`, carries guards, and preserves pre-existing titles
    let sid_untitled = "66666666-6666-6666-6666-666666666666";
    let _rx_u0 = live(&hub, sid_untitled, SessionMode::Structured, SessionStatus::Idle, 1);
    hub.get(sid_untitled).unwrap().info.lock().unwrap().cwd = repo.to_string_lossy().to_string();
    let wt_u = hub.enter_worktree(sid_untitled, None, None, None).unwrap();
    let wt_u_branch = wt_u.worktree.as_ref().unwrap().branch.clone();
    assert!(wt_u_branch.starts_with("tmp/"), "{wt_u_branch}");
    let rt_u = hub.get(sid_untitled).unwrap();
    let (tx_u, mut rx_u) = mpsc::unbounded_channel();
    rt_u.proc.lock().unwrap().cmd = Some(tx_u);
    hub.deliver(&rt_u, &hub.info(sid_untitled).unwrap(), "fix login timeout", vec![], vec![], None).unwrap();
    let prompt_u = match rx_u.try_recv().unwrap() {
        AdapterCmd::Send(p) => p.text,
        other => panic!("expected Send, got {other:?}"),
    };
    assert!(prompt_u.contains("<yi-session-naming>"), "{prompt_u}");
    assert!(prompt_u.contains("\"action\":\"session.rename\""), "{prompt_u}");
    assert!(prompt_u.contains("\"onlyIfAuto\":true"), "{prompt_u}");
    assert!(prompt_u.contains("\"action\":\"worktree.rename\""), "{prompt_u}");
    assert!(prompt_u.contains(&format!("\"expectedBranch\":\"{wt_u_branch}\"")), "{prompt_u}");
    assert!(prompt_u.contains("\"onlyIfTemporary\":true"), "{prompt_u}");
    assert!(prompt_u.contains("feat, fix, refactor"), "{prompt_u}");

    let sid_titled = "77777777-7777-7777-7777-777777777777";
    let _rx_t0 = live(&hub, sid_titled, SessionMode::Structured, SessionStatus::Idle, 1);
    hub.get(sid_titled).unwrap().info.lock().unwrap().cwd = repo.to_string_lossy().to_string();
    hub.rename(sid_titled, "Keep Existing Title").unwrap();
    let wt_t = hub.enter_worktree(sid_titled, None, None, None).unwrap();
    let wt_t_branch = wt_t.worktree.as_ref().unwrap().branch.clone();
    let rt_t = hub.get(sid_titled).unwrap();
    let (tx_t, mut rx_t) = mpsc::unbounded_channel();
    rt_t.proc.lock().unwrap().cmd = Some(tx_t);
    hub.deliver(&rt_t, &hub.info(sid_titled).unwrap(), "continue work in worktree", vec![], vec![], None).unwrap();
    let prompt_t = match rx_t.try_recv().unwrap() {
        AdapterCmd::Send(p) => p.text,
        other => panic!("expected Send, got {other:?}"),
    };
    assert!(prompt_t.contains("<yi-session-naming>"), "{prompt_t}");
    assert!(!prompt_t.contains("\"action\":\"session.rename\""), "should not instruct overwriting existing title: {prompt_t}");
    assert!(prompt_t.contains("\"action\":\"worktree.rename\""), "{prompt_t}");
    assert!(prompt_t.contains(&format!("\"expectedBranch\":\"{wt_t_branch}\"")), "{prompt_t}");
    assert!(prompt_t.contains("\"onlyIfTemporary\":true"), "{prompt_t}");
}

#[tokio::test]
async fn attached_or_shared_worktree_is_preserved_on_create_rollback_and_delete() {
    let d = tempfile::tempdir().unwrap();
    let wt_root = d.path().join("worktrees");
    let repo = d.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let run = |a: &[&str]| {
        let st = std::process::Command::new("git")
            .args(a)
            .current_dir(&repo)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .status()
            .unwrap();
        assert!(st.success(), "{a:?}");
    };
    run(&["init", "-q", "-b", "main"]);
    run(&["config", "user.email", "t@t"]);
    run(&["config", "user.name", "t"]);
    std::fs::write(repo.join("base.txt"), "base\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "init"]);

    let mut settings = DaemonSettings {
        worktree_root: Some(wt_root.to_string_lossy().to_string()),
        ..Default::default()
    };
    settings.browser.executable_path = Some(d.path().join("nonexistent-browser").to_string_lossy().into());
    let hub = Hub::new(Store::open_memory().unwrap(), settings);

    // 1. Creator session creates a clean worktree under wt_root
    let sid1 = "11111111-1111-1111-1111-111111111111";
    let _rx1 = live(&hub, sid1, SessionMode::Structured, SessionStatus::Idle, 1);
    hub.get(sid1).unwrap().info.lock().unwrap().cwd = repo.to_string_lossy().to_string();
    let wt1 = hub.enter_worktree(sid1, Some("shared-wt"), None, None).unwrap();
    let wt_path = wt1.cwd.clone();
    assert!(Path::new(&wt_path).exists());

    // 2. Failing create() on that existing worktree (worktree=false) must NOT delete it during rollback
    let res = hub.create(CreateParams {
        tool: "claude".into(),
        cwd: wt_path.clone(),
        mode: Some(SessionMode::Structured),
        worktree: false,
        browser_use: true,
        ..Default::default()
    });
    assert!(res.is_err());
    assert!(Path::new(&wt_path).exists(), "failed create on existing worktree must not delete it");

    // 3. Attaching a second session marks attached=true; deleting sid1 while sid2 uses it keeps the worktree
    let sid2 = "22222222-2222-2222-2222-222222222222";
    let _rx2 = live(&hub, sid2, SessionMode::Structured, SessionStatus::Idle, 1);
    let det = crate::gitops::detect_existing_worktree(&wt_path).unwrap();
    assert!(det.attached);
    {
        let rt2 = hub.get(sid2).unwrap();
        let mut info2 = rt2.info.lock().unwrap();
        info2.cwd = wt_path.clone();
        info2.worktree = Some(det);
    }
    hub.delete(sid1).unwrap();
    assert!(Path::new(&wt_path).exists(), "worktree still used by sid2 must be preserved");

    // 4. Deleting sid2 (attached=true) must also preserve the worktree it did not create
    hub.delete(sid2).unwrap();
    assert!(Path::new(&wt_path).exists(), "attached session delete must not remove worktree");
}

#[tokio::test]
async fn mid_turn_append_preserves_turn_checkpoint() {
    let d = tempfile::tempdir().unwrap();
    let repo = d.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let run = |a: &[&str]| {
        let st = std::process::Command::new("git")
            .args(a)
            .current_dir(&repo)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .status()
            .unwrap();
        assert!(st.success(), "{a:?}");
    };
    run(&["init", "-q", "-b", "main"]);
    run(&["config", "user.email", "t@t"]);
    run(&["config", "user.name", "t"]);
    run(&["config", "core.autocrlf", "false"]);
    std::fs::write(repo.join("a.txt"), "a0\n").unwrap();
    std::fs::write(repo.join("b.txt"), "b0\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "init"]);
    let cwd = repo.to_string_lossy().to_string();

    let hub = Hub::new(Store::open_memory().unwrap(), DaemonSettings::default());
    let sid = "cccccccc-0000-0000-0000-000000000001";
    let mut rx = live(&hub, sid, SessionMode::Structured, SessionStatus::Idle, 1);
    {
        let rt = hub.get(sid).unwrap();
        let mut i = rt.info.lock().unwrap();
        i.tool = ToolKind::Codex;
        i.cwd = cwd.clone();
    }

    hub.send(sid, "Start turn", vec![], false, None).unwrap();
    assert!(matches!(rx.try_recv(), Ok(AdapterCmd::Send(_))));
    std::fs::write(repo.join("a.txt"), "a1\n").unwrap();

    // Mid-turn steer/append on Codex joins the open turn without resetting active_checkpoint
    assert_eq!(hub.info(sid).unwrap().status, SessionStatus::Running);
    hub.send(sid, "Also edit b.txt", vec![], true, None).unwrap();
    assert!(matches!(rx.try_recv(), Ok(AdapterCmd::Send(_))));
    std::fs::write(repo.join("b.txt"), "b1\n").unwrap();

    hub.emit(sid, 0, EventBody::TurnEnd { stop_reason: Some("end_turn".into()), model: None });
    let info = hub.info(sid).unwrap();
    assert_eq!(info.checkpoints.len(), 1);
    assert_eq!(info.checkpoints[0].files_changed, 2);
}

#[tokio::test]
async fn concurrent_subdir_same_worktree_marks_concurrent_while_other_worktree_isolated() {
    let d = tempfile::tempdir().unwrap();
    let repo = d.path().join("repo");
    let sub = repo.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    let run = |dir: &Path, a: &[&str]| {
        let st = std::process::Command::new("git")
            .args(a)
            .current_dir(dir)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .status()
            .unwrap();
        assert!(st.success(), "{a:?}");
    };
    run(&repo, &["init", "-q", "-b", "main"]);
    run(&repo, &["config", "user.email", "t@t"]);
    run(&repo, &["config", "user.name", "t"]);
    run(&repo, &["config", "core.autocrlf", "false"]);
    std::fs::write(repo.join("a.txt"), "a0\n").unwrap();
    std::fs::write(sub.join("b.txt"), "b0\n").unwrap();
    std::fs::write(repo.join("c.txt"), "c0\n").unwrap();
    run(&repo, &["add", "."]);
    run(&repo, &["commit", "-qm", "init"]);

    let wt = d.path().join("linked-wt");
    run(&repo, &["worktree", "add", "-qb", "feat/other", &wt.to_string_lossy(), "main"]);

    let hub = Hub::new(Store::open_memory().unwrap(), DaemonSettings::default());
    let sid_a = "dddddddd-0000-0000-0000-000000000001";
    let sid_b = "dddddddd-0000-0000-0000-000000000002";
    let sid_c = "dddddddd-0000-0000-0000-000000000003";
    let mut rx_a = live(&hub, sid_a, SessionMode::Structured, SessionStatus::Idle, 1);
    let mut rx_b = live(&hub, sid_b, SessionMode::Structured, SessionStatus::Idle, 1);
    let mut rx_c = live(&hub, sid_c, SessionMode::Structured, SessionStatus::Idle, 1);
    hub.get(sid_a).unwrap().info.lock().unwrap().cwd = repo.to_string_lossy().to_string();
    hub.get(sid_b).unwrap().info.lock().unwrap().cwd = sub.to_string_lossy().to_string();
    hub.get(sid_c).unwrap().info.lock().unwrap().cwd = wt.to_string_lossy().to_string();

    // A in repo/ and B in repo/sub/ share the same git worktree root
    hub.send(sid_a, "Edit a.txt", vec![], false, None).unwrap();
    assert!(matches!(rx_a.try_recv(), Ok(AdapterCmd::Send(_))));
    hub.emit(sid_a, 0, EventBody::ToolCall {
        id: "ta".into(), name: "Edit".into(), title: "a.txt".into(), input: json!({}),
        diffs: vec![FileDiff { path: "a.txt".into(), old_text: None, new_text: None, unified: None }],
    });
    std::fs::write(repo.join("a.txt"), "a1\n").unwrap();

    hub.send(sid_b, "Edit b.txt", vec![], false, None).unwrap();
    assert!(matches!(rx_b.try_recv(), Ok(AdapterCmd::Send(_))));
    hub.emit(sid_b, 0, EventBody::ToolCall {
        id: "tb".into(), name: "Edit".into(), title: "b.txt".into(), input: json!({}),
        diffs: vec![FileDiff { path: "b.txt".into(), old_text: None, new_text: None, unified: None }],
    });
    std::fs::write(sub.join("b.txt"), "b1\n").unwrap();

    hub.emit(sid_b, 0, EventBody::TurnEnd { stop_reason: Some("end_turn".into()), model: None });
    hub.emit(sid_a, 0, EventBody::TurnEnd { stop_reason: Some("end_turn".into()), model: None });

    let info_a = hub.info(sid_a).unwrap();
    let info_b = hub.info(sid_b).unwrap();
    assert_eq!(info_a.checkpoints[0].paths, vec!["a.txt".to_string()]);
    assert_eq!(info_b.checkpoints[0].paths, vec!["sub/b.txt".to_string()]);

    // A in repo/ and C in linked-wt/ are isolated worktrees -> NOT marked concurrent
    hub.send(sid_a, "Edit a.txt again", vec![], false, None).unwrap();
    assert!(matches!(rx_a.try_recv(), Ok(AdapterCmd::Send(_))));
    std::fs::write(repo.join("a.txt"), "a2\n").unwrap();

    hub.send(sid_c, "Edit c.txt", vec![], false, None).unwrap();
    assert!(matches!(rx_c.try_recv(), Ok(AdapterCmd::Send(_))));
    std::fs::write(wt.join("c.txt"), "c1\n").unwrap();

    hub.emit(sid_c, 0, EventBody::TurnEnd { stop_reason: Some("end_turn".into()), model: None });
    hub.emit(sid_a, 0, EventBody::TurnEnd { stop_reason: Some("end_turn".into()), model: None });

    let info_a2 = hub.info(sid_a).unwrap();
    assert_eq!(info_a2.checkpoints.len(), 2);
    assert!(info_a2.checkpoints[1].paths.is_empty(), "separate worktree must not mark concurrent");
    assert_eq!(info_a2.checkpoints[1].files_changed, 1);
}

#[test]
fn send_and_send_queued_reject_while_worktree_busy() {
    let hub = Hub::new(Store::open_memory().unwrap(), DaemonSettings::default());
    let sid = "eeeeeeee-0000-0000-0000-000000000001";
    let _rx = live(&hub, sid, SessionMode::Structured, SessionStatus::Idle, 1);
    let rt = hub.get(sid).unwrap();
    rt.worktree_busy.store(true, std::sync::atomic::Ordering::Release);

    assert!(hub.send(sid, "hello", vec![], false, None).is_err());

    let item = Queued {
        id: "q1".into(),
        text: "queued msg".into(),
        images: vec![],
        now: false,
        origin: None,
        reads: vec![],
        human_takeover: false,
        schedule_id: None,
    };
    assert!(hub.send_queued(sid, item).is_err());
    assert_eq!(rt.queue.lock().unwrap().len(), 1);
}

#[test]
fn branch_slug_cli_target_is_strictly_same_tool_and_account() {
    let dir = tempfile::tempdir().unwrap();
    let accounts = Arc::new(crate::accounts::test_manager(
        dir.path().to_path_buf(),
        dir.path().to_path_buf(),
    ));
    let hub = Hub::with_accounts(Store::open_memory().unwrap(), DaemonSettings::default(), accounts.clone());
    let claude_a = accounts
        .save(crate::accounts::SaveAccountRequest { agent: AgentId::builtin("claude"),
id: None,
            label: Some("Claude A".into()),
            auth_kind: Some(AccountAuthKind::ApiKey),
            allow_auto_failover: Some(false),
            priority: Some(1),
            api_config: Some(ApiKeyConfig { api_key: "sk-c-a".into(), ..Default::default() }),
            verified_identity: None,
            activate: true,
        })
        .unwrap();
    let claude_b = accounts
        .save(crate::accounts::SaveAccountRequest { agent: AgentId::builtin("claude"),
id: None,
            label: Some("Claude B".into()),
            auth_kind: Some(AccountAuthKind::ApiKey),
            allow_auto_failover: Some(false),
            priority: Some(2),
            api_config: Some(ApiKeyConfig { api_key: "sk-c-b".into(), ..Default::default() }),
            verified_identity: None,
            activate: false,
        })
        .unwrap();
    let codex_a = accounts
        .save(crate::accounts::SaveAccountRequest { agent: AgentId::builtin("codex"),
id: None,
            label: Some("Codex A".into()),
            auth_kind: Some(AccountAuthKind::ApiKey),
            allow_auto_failover: Some(false),
            priority: Some(1),
            api_config: Some(ApiKeyConfig { api_key: "sk-x-a".into(), ..Default::default() }),
            verified_identity: None,
            activate: true,
        })
        .unwrap();

    // Non-Claude/Codex tools never fall back to Claude/Codex CLI naming
    for other in [
        ToolKind::Cursor,
        ToolKind::Kiro,
        ToolKind::Qoder,
        ToolKind::Codebuddy,
        ToolKind::Antigravity,
        ToolKind::Shell,
        ToolKind::Files,
    ] {
        assert!(resolve_branch_slug_cli_target(&hub, other, None).is_none());
        assert!(resolve_branch_slug_cli_target(&hub, other, Some(&claude_a.id)).is_none());
    }

    // Explicit bound account selects strictly that account; unknown ID refuses fallback
    let (t, res) = resolve_branch_slug_cli_target(&hub, ToolKind::Claude, Some(&claude_b.id)).unwrap();
    assert_eq!(t, ToolKind::Claude);
    assert_eq!(res.unwrap().id, claude_b.id);
    assert!(resolve_branch_slug_cli_target(&hub, ToolKind::Claude, Some("missing-acc")).is_none());
    assert!(resolve_branch_slug_cli_target(&hub, ToolKind::Codex, Some(&claude_a.id)).is_none());

    // Unspecified account uses only that tool's own default resolution
    let (t, res) = resolve_branch_slug_cli_target(&hub, ToolKind::Claude, None).unwrap();
    assert_eq!(t, ToolKind::Claude);
    assert_eq!(res.unwrap().id, claude_a.id);

    let (t, res) = resolve_branch_slug_cli_target(&hub, ToolKind::Codex, None).unwrap();
    assert_eq!(t, ToolKind::Codex);
    assert_eq!(res.unwrap().id, codex_a.id);
}

#[tokio::test]
async fn clear_and_set_mode_reject_concurrent_sends_and_resumes() {
    let dir = tempfile::tempdir().unwrap();
    let accounts = Arc::new(crate::accounts::test_manager(
        dir.path().join("base"),
        dir.path().join("home"),
    ));
    let hub = Hub::with_accounts(Store::open_memory().unwrap(), DaemonSettings::default(), accounts);
    let sid = "ffffffff-0000-0000-0000-000000000001";
    let mut rx = live(&hub, sid, SessionMode::Structured, SessionStatus::Idle, 1);
    let rt = hub.get(sid).unwrap();
    rt.info.lock().unwrap().cwd = dir.path().to_string_lossy().to_string();
    hub.store.save_session(&hub.info(sid).unwrap()).unwrap();

    rt.clearing.store(true, std::sync::atomic::Ordering::Release);
    assert!(hub.send(sid, "hi", vec![], false, None).is_err());
    assert!(hub.resume(sid, 120, 32).is_err());
    assert!(hub.queue_action(sid, &json!({ "action": "pause" })).is_err());
    assert!(hub.clear(sid).await.is_err());
    assert!(hub.set_mode(sid, SessionMode::Terminal).await.is_err());
    assert!(hub.enter_worktree(sid, None, None, None).is_err());
    rt.clearing.store(false, std::sync::atomic::Ordering::Release);

    rt.transitioning.store(true, std::sync::atomic::Ordering::Release);
    assert!(hub.send(sid, "hi", vec![], false, None).is_err());
    assert!(hub.resume(sid, 120, 32).is_err());
    assert!(hub.queue_action(sid, &json!({ "action": "pause" })).is_err());
    assert!(hub.clear(sid).await.is_err());
    assert!(hub.set_mode(sid, SessionMode::Terminal).await.is_err());
    assert!(hub.enter_worktree(sid, None, None, None).is_err());
    rt.transitioning.store(false, std::sync::atomic::Ordering::Release);

    rt.queue.lock().unwrap().push_back(Queued {
        id: "q1".into(),
        text: "queued".into(),
        images: vec![],
        now: false,
        origin: None,
        reads: vec![],
        human_takeover: false,
        schedule_id: None,
    });
    rt.turn.lock().unwrap().last_text = "leftover".into();
    rt.turn.lock().unwrap().pending.insert("req1".into());
    rt.turn.lock().unwrap().active_checkpoint = Some(ActiveCheckpoint {
        turn: 1,
        user_seq: 1,
        base_ref: "refs/yi/checkpoints/x".into(),
        base_tree: "tree".into(),
        worktree_key: "wt".into(),
        shared_concurrent: false,
    });

    let killer = tokio::spawn(async move {
        while let Some(cmd) = rx.recv().await {
            if matches!(cmd, AdapterCmd::Kill) {
                break;
            }
        }
    });
    hub.clear(sid).await.unwrap();
    let _ = killer.await;

    assert!(rt.queue.lock().unwrap().is_empty());
    assert!(rt.turn.lock().unwrap().last_text.is_empty());
    assert!(rt.turn.lock().unwrap().pending.is_empty());
    assert!(rt.turn.lock().unwrap().active_checkpoint.is_none());
    let info = hub.info(sid).unwrap();
    assert!(info.external_id.is_none());
    assert!(info.checkpoints.is_empty());
    let events = hub.store.events_since(sid, 0, 100).unwrap();
    assert!(matches!(events.last().map(|e| &e.body), Some(EventBody::Cleared {})));
}

#[test]
fn deleted_session_ignores_delayed_activity_and_persist_updates() {
    let dir = tempfile::tempdir().unwrap();
    let accounts = Arc::new(crate::accounts::test_manager(
        dir.path().join("base"),
        dir.path().join("home"),
    ));
    let hub = Hub::with_accounts(Store::open_memory().unwrap(), DaemonSettings::default(), accounts);
    let sid = "ffffffff-0000-0000-0000-000000000002";
    let _rx = live(&hub, sid, SessionMode::Structured, SessionStatus::Running, 1);
    hub.store.save_session(&hub.info(sid).unwrap()).unwrap();
    let rt_keep = hub.get(sid).unwrap();
    assert!(Arc::strong_count(&rt_keep) > 1);

    let mut bus = hub.bus.subscribe();
    hub.delete(sid).unwrap();

    let mut saw_removed = false;
    while let Ok(msg) = bus.try_recv() {
        if msg.method == methods::EV_SESSION_REMOVED && msg.params["sessionId"] == sid {
            saw_removed = true;
        }
    }
    assert!(saw_removed);

    rt_keep.activity_push.lock().unwrap().0 = 0;
    hub.push_activity(&rt_keep, 9_999_999_999_999);
    assert!(
        hub.persist_info_best_effort(&rt_keep, |i| {
            i.title = "zombie".into();
            true
        })
        .is_none()
    );
    hub.emit(sid, 0, EventBody::system("zombie"));

    while let Ok(msg) = bus.try_recv() {
        assert_ne!(msg.method, methods::EV_SESSION_UPDATED);
        assert_ne!(msg.method, methods::EV_SESSION_EVENT);
    }
    assert!(hub.store.load_sessions().unwrap().into_iter().all(|s| s.id != sid));
}

#[test]
fn queue_dispatch_failure_requeues_before_commit_and_pauses_after_turn() {
    let dir = tempfile::tempdir().unwrap();
    let accounts = Arc::new(crate::accounts::test_manager(
        dir.path().join("base"),
        dir.path().join("home"),
    ));
    let hub = Hub::with_accounts(Store::open_memory().unwrap(), DaemonSettings::default(), accounts.clone());
    let sid = "ffffffff-0000-0000-0000-000000000003";
    let _rx = live(&hub, sid, SessionMode::Structured, SessionStatus::Idle, 1);
    let rt = hub.get(sid).unwrap();
    rt.info.lock().unwrap().cwd = dir.path().to_string_lossy().to_string();
    hub.store.save_session(&hub.info(sid).unwrap()).unwrap();

    rt.queue.lock().unwrap().push_back(Queued {
        id: "q-missing-img".into(),
        text: "hello".into(),
        images: vec![ImageRef { id: "missing.png".into(), mime_type: "image/png".into() }],
        now: false,
        origin: None,
        reads: vec![],
        human_takeover: false,
        schedule_id: None,
    });
    hub.set_queue_paused(&rt, Some("user"));
    hub.sync_queue(&rt);

    // Before-commit failure on resume restores item at queue front
    assert!(hub.queue_action(sid, &json!({ "action": "resume" })).is_err());
    assert_eq!(rt.queue.lock().unwrap().len(), 1);
    assert!(hub.info(sid).unwrap().queue_paused.is_none());

    // Before-commit failure on sendNow restores item at queue front
    assert!(hub.queue_action(sid, &json!({ "action": "sendNow", "id": "q-missing-img" })).is_err());
    assert_eq!(rt.queue.lock().unwrap().len(), 1);

    // Before-commit failure in after_turn restores item, pauses queue ("error"), and emits Error
    hub.after_turn(sid, 0, Some("end_turn"));
    assert_eq!(rt.queue.lock().unwrap().len(), 1);
    assert_eq!(hub.info(sid).unwrap().queue_paused.as_deref(), Some("error"));
    let events = hub.store.events_since(sid, 0, 100).unwrap();
    assert!(matches!(events.last().map(|e| &e.body), Some(EventBody::Error { .. })));

    // Part B: post-commit dead-channel failure rolls back turn & checkpoint without duplicating queued item
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let run = |a: &[&str]| {
        let st = std::process::Command::new("git")
            .args(a)
            .current_dir(&repo)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .status()
            .unwrap();
        assert!(st.success(), "{a:?}");
    };
    run(&["init", "-q", "-b", "main"]);
    run(&["config", "user.email", "t@t"]);
    run(&["config", "user.name", "t"]);
    std::fs::write(repo.join("f.txt"), "v0\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "init"]);

    let cursor_cfg_dir = dir.path().join("home/.config/cursor");
    let cursor_dot_dir = dir.path().join("home/.cursor");
    std::fs::create_dir_all(&cursor_cfg_dir).unwrap();
    std::fs::create_dir_all(&cursor_dot_dir).unwrap();
    let jwt = "eyJhbGciOiJub25lIn0.eyJzdWIiOiJhdXRoMHx1MSIsInR5cGUiOiJzZXNzaW9uIn0.sig";
    std::fs::write(
        cursor_cfg_dir.join("auth.json"),
        json!({ "accessToken": jwt, "refreshToken": jwt }).to_string(),
    )
    .unwrap();
    std::fs::write(
        cursor_dot_dir.join("cli-config.json"),
        r#"{"authInfo":{"email":"oauth@example.com","authId":"auth0|u1"}}"#,
    )
    .unwrap();
    let oauth_acc = accounts.capture(&AgentId::builtin("cursor"), Some("Cursor OAuth")).unwrap();
    std::fs::remove_file(
        dir.path()
            .join("base/accounts/cursor")
            .join(&oauth_acc.id)
            .join("snapshot.json"),
    )
    .unwrap();
    let sid_b = "ffffffff-0000-0000-0000-000000000013";
    let rx_b = live(&hub, sid_b, SessionMode::Structured, SessionStatus::Idle, 1);
    let rt_b = hub.get(sid_b).unwrap();
    {
        let mut i = rt_b.info.lock().unwrap();
        i.tool = ToolKind::Cursor;
        i.account_id = Some(oauth_acc.id);
        i.cwd = repo.to_string_lossy().to_string();
    }
    hub.store.save_session(&hub.info(sid_b).unwrap()).unwrap();
    rt_b.queue.lock().unwrap().push_back(Queued {
        id: "q-after-commit".into(),
        text: "committed msg".into(),
        images: vec![],
        now: false,
        origin: None,
        reads: vec![],
        human_takeover: false,
        schedule_id: None,
    });
    hub.sync_queue(&rt_b);

    let rx_cell = std::sync::Mutex::new(Some(rx_b));
    *hub.after_user_emit_hook.lock().unwrap() = Some(Box::new(move |_| {
        drop(rx_cell.lock().unwrap().take());
    }));
    hub.after_turn(sid_b, 0, Some("end_turn"));

    assert!(rt_b.queue.lock().unwrap().is_empty(), "committed item must not be re-queued");
    assert!(rt_b.turn.lock().unwrap().active_checkpoint.is_none(), "checkpoint must be cleaned up");
    let info_b = hub.info(sid_b).unwrap();
    assert!(info_b.turn.is_none(), "unstarted turn must roll back");
    assert_eq!(info_b.status, SessionStatus::Exited);
    let events_b = hub.store.events_since(sid_b, 0, 100).unwrap();
    assert!(matches!(events_b.last().map(|e| &e.body), Some(EventBody::Error { .. })));
}

#[test]
fn append_event_failure_rolls_back_info_and_skips_broadcast() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("agentd.db");
    let store = Store::open(&db_path).unwrap();
    let accounts = Arc::new(crate::accounts::test_manager(
        dir.path().join("base"),
        dir.path().join("home"),
    ));
    let hub = Hub::with_accounts(store, DaemonSettings::default(), accounts);
    let sid = "ffffffff-0000-0000-0000-000000000004";
    let _rx = live(&hub, sid, SessionMode::Structured, SessionStatus::Idle, 1);
    hub.get(sid).unwrap().info.lock().unwrap().cwd = dir.path().to_string_lossy().to_string();
    hub.store.save_session(&hub.info(sid).unwrap()).unwrap();

    let raw = rusqlite::Connection::open(&db_path).unwrap();
    raw.execute(
        "CREATE TRIGGER fail_events_insert BEFORE INSERT ON events \
         BEGIN SELECT RAISE(ABORT, 'injected write failure'); END;",
        [],
    )
    .unwrap();
    drop(raw);

    let mut bus = hub.bus.subscribe();
    assert!(hub.send(sid, "hello", vec![], false, None).is_err());

    let info = hub.info(sid).unwrap();
    assert_eq!(info.last_seq, 0);
    assert!(info.turn.is_none());
    assert_eq!(info.status, SessionStatus::Idle);
    while let Ok(msg) = bus.try_recv() {
        assert_ne!(msg.method, methods::EV_SESSION_EVENT);
        assert_ne!(msg.method, methods::EV_SESSION_UPDATED);
    }
}

#[test]
fn turn_end_finalizes_checkpoint_before_idle_broadcast_and_avoids_ref_collision() {
    let d = tempfile::tempdir().unwrap();
    let repo = d.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let run = |a: &[&str]| {
        let st = std::process::Command::new("git")
            .args(a)
            .current_dir(&repo)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .status()
            .unwrap();
        assert!(st.success(), "{a:?}");
    };
    run(&["init", "-q", "-b", "main"]);
    run(&["config", "user.email", "t@t"]);
    run(&["config", "user.name", "t"]);
    run(&["config", "core.autocrlf", "false"]);
    std::fs::write(repo.join("a.txt"), "a0\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "init"]);

    let accounts = Arc::new(crate::accounts::test_manager(
        d.path().join("base"),
        d.path().join("home"),
    ));
    let hub = Hub::with_accounts(Store::open_memory().unwrap(), DaemonSettings::default(), accounts);
    let sid = "ffffffff-0000-0000-0000-000000000005";
    let mut rx = live(&hub, sid, SessionMode::Structured, SessionStatus::Idle, 1);
    let rt = hub.get(sid).unwrap();
    rt.info.lock().unwrap().cwd = repo.to_string_lossy().to_string();

    hub.send(sid, "Edit a.txt", vec![], false, None).unwrap();
    assert!(matches!(rx.try_recv(), Ok(AdapterCmd::Send(_))));
    std::fs::write(repo.join("a.txt"), "a1\n").unwrap();

    let mut bus = hub.bus.subscribe();
    hub.emit(sid, 0, EventBody::TurnEnd { stop_reason: Some("end_turn".into()), model: None });

    let ups = updates(&mut bus);
    let idle_ups: Vec<_> = ups.into_iter().filter(|u| u.status == SessionStatus::Idle).collect();
    assert_eq!(idle_ups.len(), 1, "must emit exactly one Idle broadcast");
    assert_eq!(idle_ups[0].checkpoints.len(), 1);
    assert_eq!(idle_ups[0].checkpoints[0].turn, 1);
    assert_eq!(idle_ups[0].checkpoints[0].files_changed, 1);

    // Even if persisted checkpoints were trimmed/cleared, next_checkpoint_turn prevents ref collision
    {
        let mut i = rt.info.lock().unwrap();
        i.checkpoints.clear();
    }
    rt.turn.lock().unwrap().next_checkpoint_turn = 5;

    hub.send(sid, "Edit a.txt again", vec![], false, None).unwrap();
    assert!(matches!(rx.try_recv(), Ok(AdapterCmd::Send(_))));
    std::fs::write(repo.join("a.txt"), "a2\n").unwrap();
    hub.emit(sid, 0, EventBody::TurnEnd { stop_reason: Some("end_turn".into()), model: None });

    let info2 = hub.info(sid).unwrap();
    assert_eq!(info2.checkpoints.len(), 1);
    assert_eq!(info2.checkpoints[0].turn, 6);
    assert!(info2.checkpoints[0].base_ref.contains("/t6-"));
    assert!(info2.checkpoints[0].end_ref.as_deref().is_some_and(|r| r.contains("/t6-")));
}
#[test]
fn process_and_turn_rt_reset_clears_all_transient_fields_on_clear_and_mode_switch() {
    let hub = Hub::new(Store::open_memory().unwrap(), DaemonSettings::default());
    let _rx = live(&hub, "s-reset", SessionMode::Structured, SessionStatus::Idle, 0);
    let rt = hub.get("s-reset").unwrap();

    rt.queue.lock().unwrap().push_back(Queued {
        id: "q1".into(),
        text: "queued".into(),
        images: vec![],
        now: false,
        origin: None,
        reads: vec![],
        human_takeover: false,
        schedule_id: None,
    });
    rt.term.lock().unwrap().extend(b"hello");
    rt.watch_active.store(true, Ordering::Relaxed);
    {
        let mut proc = rt.proc.lock().unwrap();
        proc.commands.push(SlashCommand {
            name: "test".into(),
            description: "desc".into(),
            hint: String::new(),
            kind: None,
            display_name: None,
            scope: None,
        });
        proc.commands_key = Some("codex|/tmp|".into());
        proc.restart_pending = true;
    }
    {
        let mut turn = rt.turn.lock().unwrap();
        turn.pending.insert("req-1".into());
        turn.pending_briefs.push(PendingBrief {
            request_id: "req-1".into(),
            tool_name: "Bash".into(),
            title: "Run".into(),
            title_detail: None,
            detail_kind: None,
            detail: None,
            at: 1,
            question: false,
            options: vec![],
        });
        turn.last_text = "reply".into();
        turn.live_text.push("m1", "delta", 1, 0, LIVE_STREAM_MAX_BYTES);
        turn.live_thinking.push("t1", "thought", 1, 0, LIVE_STREAM_MAX_BYTES);
        turn.turn_files.insert("a.rs".into());
        turn.active_checkpoint = Some(ActiveCheckpoint {
            turn: 2,
            user_seq: 3,
            base_ref: "refs/yi/checkpoints/s-reset/t2-1-base".into(),
            base_tree: "tree1".into(),
            worktree_key: "wt".into(),
            shared_concurrent: false,
        });
        turn.side_context_pending = true;
        turn.interrupted = true;
        turn.resume_token = 10;
        turn.limited = true;
        turn.limit_probing = true;
        turn.pending_handoff = Some("handoff".into());
        turn.pending_failover = Some(("acc2".into(), Some(99), Some("5h".into())));
        turn.failover_tried.push("acc1".into());
        turn.native_plan = Some((PathBuf::from("/tmp/q"), vec![]));
        turn.next_checkpoint_turn = 7;
    }

    let stale_mode = rt.reset_runtime_state(ResetKind::ModeSwitch);
    assert_eq!(stale_mode.as_deref(), Some("refs/yi/checkpoints/s-reset/t2-1-base"));
    assert!(rt.queue.lock().unwrap().is_empty());
    assert!(rt.term.lock().unwrap().is_empty());
    assert!(!rt.watch_active.load(Ordering::Relaxed));
    {
        let proc = rt.proc.lock().unwrap();
        assert!(proc.commands.is_empty());
        assert!(proc.commands_key.is_none());
        assert!(!proc.restart_pending);
    }
    {
        let turn = rt.turn.lock().unwrap();
        assert!(turn.pending.is_empty());
        assert!(turn.pending_briefs.is_empty());
        assert!(turn.last_text.is_empty());
        assert!(turn.live_text.is_empty());
        assert!(turn.live_thinking.is_empty());
        assert!(turn.turn_files.is_empty());
        assert!(turn.active_checkpoint.is_none());
        assert!(!turn.interrupted);
        assert_eq!(turn.resume_token, 11);
        assert!(!turn.limited);
        assert!(!turn.limit_probing);
        assert!(turn.pending_failover.is_none());
        assert!(turn.failover_tried.is_empty());
        assert!(turn.native_plan.is_none());
        // ModeSwitch preserves handoff and checkpoint turn floor
        assert!(turn.side_context_pending);
        assert_eq!(turn.pending_handoff.as_deref(), Some("handoff"));
        assert_eq!(turn.next_checkpoint_turn, 7);
    }

    // Clear also clears side_context_pending, pending_handoff, and next_checkpoint_turn
    {
        let mut turn = rt.turn.lock().unwrap();
        turn.active_checkpoint = Some(ActiveCheckpoint {
            turn: 8,
            user_seq: 9,
            base_ref: "refs/yi/checkpoints/s-reset/t8-2-base".into(),
            base_tree: "tree2".into(),
            worktree_key: "wt".into(),
            shared_concurrent: false,
        });
    }
    let stale_clear = rt.reset_runtime_state(ResetKind::Clear);
    assert_eq!(stale_clear.as_deref(), Some("refs/yi/checkpoints/s-reset/t8-2-base"));
    let turn = rt.turn.lock().unwrap();
    assert_eq!(turn.resume_token, 12);
    assert!(!turn.side_context_pending);
    assert!(turn.pending_handoff.is_none());
    assert_eq!(turn.next_checkpoint_turn, 0);
}

#[test]
fn process_rt_retire_cmd_and_invalidate_bump_generation_atomically() {
    let mut proc = ProcessRt::new();
    assert_eq!(proc.generation, 0);
    assert!(proc.retire_cmd().is_none());
    assert_eq!(proc.generation, 0, "retire_cmd with no cmd leaves generation untouched");

    let (tx, _rx) = mpsc::unbounded_channel();
    proc.cmd = Some(tx);
    assert!(proc.retire_cmd().is_some());
    assert!(proc.cmd.is_none());
    assert_eq!(proc.generation, 1);

    assert!(proc.invalidate().is_none());
    assert_eq!(proc.generation, 2, "invalidate always bumps generation even when cmd is None");

    let (tx2, _rx2) = mpsc::unbounded_channel();
    proc.cmd = Some(tx2);
    assert!(proc.invalidate().is_some());
    assert!(proc.cmd.is_none());
    assert_eq!(proc.generation, 3);
}

#[test]
fn sync_qoder_plan_emits_without_holding_turn_lock_deadlock() {
    let (hub, _em, _rx) = test_emitter();
    test_set_tool(&hub, "s", ToolKind::Qoder);
    let config = tempfile::tempdir().unwrap();
    let native_id = uuid::Uuid::new_v4().to_string();
    hub.set_external_id("s", &native_id);
    let task_dir = config.path().join("tasks").join(&native_id);
    std::fs::create_dir_all(&task_dir).unwrap();
    std::fs::write(task_dir.join("1.json"), r#"{"subject":"Plan step","status":"in_progress"}"#).unwrap();

    assert!(hub.sync_native_plan_dir("s", 0, config.path()));
    assert!(hub.sync_native_plan_dir("s", 0, config.path()));

    let events = hub.backlog("s", 0).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0].body,
        EventBody::Plan {
            entries: vec![PlanEntry {
                content: "#1 Plan step".into(),
                status: "in_progress".into(),
            }],
            session_scoped: true,
        }
    );
}

#[test]
fn concurrent_emit_and_side_context_digest_no_deadlock() {
    let hub = Hub::new(Store::open_memory().unwrap(), DaemonSettings::default());
    let _rx = live(&hub, "parent", SessionMode::Structured, SessionStatus::Running, 0);
    std::thread::scope(|scope| {
        let h1 = &hub;
        scope.spawn(move || {
            for i in 0..40 {
                h1.emit("parent", 0, EventBody::assistant_delta(format!("m-{i}"), format!("chunk-{i} ")));
                h1.emit(
                    "parent",
                    0,
                    EventBody::AssistantText {
                        id: format!("m-{i}"),
                        text: format!("reply-{i}"),
                    },
                );
                h1.emit(
                    "parent",
                    0,
                    EventBody::TurnEnd {
                        stop_reason: Some("end_turn".into()),
                        model: None,
                    },
                );
            }
        });
        let h2 = &hub;
        scope.spawn(move || {
            for _ in 0..40 {
                let digest = h2.side_context_digest("parent");
                assert!(digest.contains("<yi-side-context>"));
            }
        });
    });
}

#[cfg(test)]
mod attach_tests {
    #[test]
    fn attach_names() {
        let home = crate::paths::ensure_test_home();
        let s1_uploads = home.join("uploads").join("s1");
        let _ = std::fs::remove_dir_all(&s1_uploads);
        let scratch = tempfile::tempdir().unwrap();
        let a = crate::hub::attach_file("s1", "../my notes.txt", "aGk=").unwrap();
        let b = crate::hub::attach_file("s1", "my notes.txt", "aGk=").unwrap();
        let (a, b) = (a["path"].as_str().unwrap().to_string(), b["path"].as_str().unwrap().to_string());
        assert!(a.ends_with("my_notes.txt") && a.contains("files"), "{a}");
        assert!(b.ends_with("my_notes (1).txt"), "{b}");
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "hi");
        // Chunked upload: later chunks append to the end; files outside the directory or nonexistent files are refused
        crate::hub::attach_append("s1", &a, "IHRoZXJl").unwrap();
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "hi there");
        let outside = scratch.path().join("x.txt");
        std::fs::write(&outside, "x").unwrap();
        assert!(crate::hub::attach_append("s1", &outside.display().to_string(), "aGk=").is_err());
        assert!(crate::hub::attach_append("s2", &a, "aGk=").is_err());
        let gone = a.replace("my_notes.txt", "gone.txt");
        assert!(crate::hub::attach_append("s1", &gone, "aGk=").is_err());
        #[cfg(unix)]
        {
            let target = scratch.path().join("secret-target.txt");
            std::fs::write(&target, "untouched").unwrap();
            let sym = std::path::Path::new(&a).parent().unwrap().join("evil-link.txt");
            std::os::unix::fs::symlink(&target, &sym).unwrap();
            let err = crate::hub::attach_append("s1", &sym.display().to_string(), "cHduZWQ=")
                .expect_err("attach_append must reject symlinks inside uploads/<sid>/files/");
            let app_err = err
                .downcast_ref::<yi_proto::AppError>()
                .expect("expected AppError");
            assert_eq!(app_err.code, yi_proto::error_codes::FORBIDDEN);
            assert_eq!(
                app_err.detail.as_ref().map(|d| d.key.as_str()),
                Some("session.attachWrongDir")
            );
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "untouched");
        }
        let _ = std::fs::remove_dir_all(&s1_uploads);
    }

    #[test]
    fn attach_append_rejects_symlinks_and_non_regular_files_without_modifying_target() {
        let tmp = tempfile::tempdir().unwrap();
        let files_dir = tmp.path().join("uploads").join("s-sec").join("files");
        std::fs::create_dir_all(&files_dir).unwrap();
        let outside_target = tmp.path().join("outside-target.txt");
        std::fs::write(&outside_target, "original-content").unwrap();

        // Reject subdirectories inside files_dir on all platforms.
        let sub_dir = files_dir.join("nested");
        std::fs::create_dir(&sub_dir).unwrap();
        let dir_err = crate::hub::attach_append_in_dir(
            &files_dir,
            &sub_dir.display().to_string(),
            "aGk=",
        )
        .expect_err("attach_append must reject directories");
        let dir_app_err = dir_err
            .downcast_ref::<yi_proto::AppError>()
            .expect("expected AppError");
        assert_eq!(dir_app_err.code, yi_proto::error_codes::FORBIDDEN);
        assert_eq!(
            dir_app_err.detail.as_ref().map(|d| d.key.as_str()),
            Some("session.attachWrongDir")
        );

        // Missing file still reports session.uploadFileMissing.
        let missing = files_dir.join("does-not-exist.txt");
        let miss_err = crate::hub::attach_append_in_dir(
            &files_dir,
            &missing.display().to_string(),
            "aGk=",
        )
        .expect_err("missing file must fail");
        let miss_app_err = miss_err
            .downcast_ref::<yi_proto::AppError>()
            .expect("expected AppError");
        assert_eq!(miss_app_err.code, yi_proto::error_codes::NOT_FOUND);
        assert_eq!(
            miss_app_err.detail.as_ref().map(|d| d.key.as_str()),
            Some("session.uploadFileMissing")
        );

        // Symlink inside files_dir pointing outside must be rejected and leave target untouched.
        let sym_path = files_dir.join("symlink-escape.txt");
        let symlink_created = {
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&outside_target, &sym_path).unwrap();
                true
            }
            #[cfg(windows)]
            {
                std::os::windows::fs::symlink_file(&outside_target, &sym_path).is_ok()
            }
        };
        if symlink_created {
            let err = crate::hub::attach_append_in_dir(
                &files_dir,
                &sym_path.display().to_string(),
                "YXBwZW5kZWQ=",
            )
            .expect_err("attach_append must reject symlink inside upload directory");
            let app_err = err
                .downcast_ref::<yi_proto::AppError>()
                .expect("expected AppError");
            assert_eq!(app_err.code, yi_proto::error_codes::FORBIDDEN);
            assert_eq!(
                app_err.detail.as_ref().map(|d| d.key.as_str()),
                Some("session.attachWrongDir")
            );
            assert_eq!(
                std::fs::read_to_string(&outside_target).unwrap(),
                "original-content",
                "symlink target must never be modified"
            );
        }

        // Dangling symlink must also be rejected as forbidden rather than missing.
        #[cfg(unix)]
        {
            let dangling = files_dir.join("dangling-link.txt");
            std::os::unix::fs::symlink(tmp.path().join("nonexistent-target.txt"), &dangling)
                .unwrap();
            let err = crate::hub::attach_append_in_dir(
                &files_dir,
                &dangling.display().to_string(),
                "aGk=",
            )
            .expect_err("attach_append must reject dangling symlinks");
            let app_err = err
                .downcast_ref::<yi_proto::AppError>()
                .expect("expected AppError");
            assert_eq!(app_err.code, yi_proto::error_codes::FORBIDDEN);
            assert_eq!(
                app_err.detail.as_ref().map(|d| d.key.as_str()),
                Some("session.attachWrongDir")
            );
        }
    }
}

#[cfg(test)]
mod settings_tests {
    use super::super::*;

    #[test]
    fn concurrent_settings_and_ui_lang_updates_stay_consistent_with_disk() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("settings.json");
        let hub = Hub::new(crate::store::Store::open_memory().unwrap(), DaemonSettings::default());

        let save_to = |s: &DaemonSettings| -> Result<()> {
            std::thread::sleep(std::time::Duration::from_millis(2));
            std::fs::write(&path, serde_json::to_string_pretty(s)?)?;
            Ok(())
        };

        std::thread::scope(|scope| {
            let h1 = &hub;
            let s1 = &save_to;
            scope.spawn(move || {
                for i in 1..=10u32 {
                    h1.update_settings_with(serde_json::json!({ "idleReleaseMinutes": i }), s1)
                        .unwrap();
                }
            });
            let h2 = &hub;
            let s2 = &save_to;
            scope.spawn(move || {
                for i in 0..10u32 {
                    let lang = if i % 2 == 0 { "en" } else { "zh" };
                    h2.set_ui_lang_with(lang, s2).unwrap();
                }
            });
        });

        let disk: DaemonSettings = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let mem = hub.settings.read().unwrap().clone();
        assert_eq!(serde_json::to_value(&disk).unwrap(), serde_json::to_value(&mem).unwrap());
        assert_eq!(mem.idle_release_minutes, Some(10));
        assert_eq!(mem.ui_lang.as_deref(), Some("zh"));
    }

    fn model(id: &str) -> ModelOption {
        ModelOption { id: id.into(), name: id.into(), description: String::new(), resolved: String::new(),
            efforts: vec![], default_effort: String::new() }
    }

    fn session_model_ids(hub: &Arc<Hub>, sid: &str) -> Vec<String> {
        hub.session_models(sid).unwrap()["models"].as_array().unwrap().iter()
            .map(|m| m["id"].as_str().unwrap().to_string()).collect()
    }

    #[test]
    fn refreshed_models_reach_a_running_session() {
        let (hub, em, _rx) = test_emitter();
        test_set_tool(&hub, "s", ToolKind::Codex);
        // The process reported its list when it started; later lists only come from a refresh
        em.models(vec![model("gpt-old")]);
        assert_eq!(session_model_ids(&hub, "s"), ["gpt-old"]);
        let saved = hub.apply_refreshed_models(ToolKind::Codex, None, &[model("gpt-old"), model("gpt-new")]);
        assert_eq!(saved.len(), 2);
        assert_eq!(session_model_ids(&hub, "s"), ["gpt-old", "gpt-new"]);
        assert_eq!(hub.cached_models(ToolKind::Codex, None).len(), 2);
        // Another tool's refresh leaves this session alone
        hub.apply_refreshed_models(ToolKind::Claude, None, &[model("opus")]);
        assert_eq!(session_model_ids(&hub, "s"), ["gpt-old", "gpt-new"]);
    }

    #[test]
    fn a_refresh_that_drops_the_thinking_level_tells_the_running_adapter() {
        let (hub, em, mut rx) = test_emitter();
        test_set_tool(&hub, "s", ToolKind::Codex);
        let with_high = ModelOption { efforts: vec!["high".into()], ..model("gpt") };
        em.models(vec![with_high]);
        {
            let rt = hub.get("s").unwrap();
            let mut i = rt.info.lock().unwrap();
            i.model = Some("gpt".into());
            i.effort = Some("high".into());
        }
        while rx.try_recv().is_ok() {}
        hub.apply_refreshed_models(ToolKind::Codex, None, &[ModelOption { efforts: vec!["low".into()], ..model("gpt") }]);
        assert_eq!(hub.get("s").unwrap().info.lock().unwrap().effort, None);
        let mut sent = vec![];
        while let Ok(cmd) = rx.try_recv() { sent.push(format!("{cmd:?}")); }
        assert!(sent.iter().any(|c| c == "SetEffort(\"\")"), "{sent:?}");
    }

    #[test]
    fn a_cut_short_cursor_refresh_keeps_the_saved_list() {
        let (hub, em, _rx) = test_emitter();
        test_set_tool(&hub, "s", ToolKind::Cursor);
        let many: Vec<_> = (0..10).map(|i| model(&format!("m{i}"))).collect();
        em.models(many.clone());
        let saved = hub.apply_refreshed_models(ToolKind::Cursor, None, &[model("auto")]);
        // The saved list may also hold other tests' Cursor models (they share the test models file)
        assert!(saved.len() >= 10);
        assert_eq!(session_model_ids(&hub, "s"), saved.iter().map(|m| m.id.clone()).collect::<Vec<_>>());
    }
}

#[test]
fn on_account_updated_releases_proc_lock_before_persisting_info() {
    let (hub, accounts, _tmp) = claude_key_hub();
    let view = accounts
        .save(crate::accounts::SaveAccountRequest { agent: AgentId::builtin("claude"),
id: None,
            label: Some("acc".into()),
            auth_kind: Some(AccountAuthKind::ApiKey),
            allow_auto_failover: None,
            priority: None,
            api_config: Some(ApiKeyConfig { api_key: "sk-ant-acc".into(), ..Default::default() }),
            verified_identity: None,
            activate: false,
        })
        .unwrap();

    for i in 0..24 {
        let sid = format!("acct-lock-{i}");
        let mut rx = live(&hub, &sid, SessionMode::Structured, SessionStatus::Idle, 0);
        {
            let rt = hub.get(&sid).unwrap();
            let mut info = rt.info.lock().unwrap();
            info.tool = ToolKind::Claude;
            info.account_id = Some(view.id.clone());
            info.account_label = Some(view.label.clone());
            rt.proc.lock().unwrap().mcp_fingerprint = "stale-fingerprint".into();
        }
        let barrier = std::sync::Barrier::new(2);
        let em = Emitter { hub: hub.clone(), sid: sid.clone(), gen: 0 };
        std::thread::scope(|scope| {
            scope.spawn(|| {
                barrier.wait();
                for n in 0..8 {
                    em.event(reply(&format!("ev-{n}")));
                }
            });
            barrier.wait();
            hub.on_account_updated(&AgentId::builtin("claude"), &view);
        });
        assert_eq!(hub.get(&sid).unwrap().info.lock().unwrap().status, SessionStatus::Exited);
        assert!(matches!(rx.try_recv(), Ok(AdapterCmd::Kill)));
    }
}

#[tokio::test]
async fn auto_resume_paused_restore_and_dismiss_flow() {
    let hub = Hub::new(crate::store::Store::open_memory().unwrap(), DaemonSettings::default());
    let mut rx = live(&hub, "s-pause", SessionMode::Structured, SessionStatus::Running, 0);
    let em = Emitter { hub: hub.clone(), sid: "s-pause".into(), gen: 0 };

    // Exceed MAX_AUTO_RESUMES: pauses and persists auto_resume_paused
    let resets_future = now_ms() + 3_600_000;
    for _ in 0..=MAX_AUTO_RESUMES {
        em.event(crate::adapters::limit_hit(Some(resets_future), Some("five_hour".into())));
        em.event(EventBody::TurnEnd { stop_reason: Some("error".into()), model: None });
    }
    let paused_info = hub.info("s-pause").unwrap();
    assert!(paused_info.auto_resume.is_none());
    assert_eq!(paused_info.limit_hits, MAX_AUTO_RESUMES + 1);
    assert_eq!(
        paused_info.auto_resume_paused,
        Some(yi_proto::AutoResumePaused {
            resets_at: Some(resets_future),
            limit: Some("five_hour".into()),
            reason: "repeated".into(),
            hits: MAX_AUTO_RESUMES + 1,
        })
    );
    let loaded = hub.store.load_sessions().unwrap();
    assert_eq!(
        loaded.iter().find(|x| x.id == "s-pause").unwrap().auto_resume_paused,
        paused_info.auto_resume_paused
    );

    // Restore while reset is still in the future: resets limit_hits and re-arms countdown
    hub.auto_resume_action("s-pause", "restore").unwrap();
    let restored = hub.info("s-pause").unwrap();
    assert_eq!(restored.limit_hits, 0);
    assert!(restored.auto_resume_paused.is_none());
    assert_eq!(restored.auto_resume.as_ref().map(|a| a.at), Some(resets_future + AUTO_RESUME_DELAY_MS));
    assert_eq!(limit_phases(&hub, "s-pause").last().map(String::as_str), Some("scheduled:restored"));

    // Trip again with the 4th hit already past the reset window -> restore sends continue immediately
    hub.cancel_resume("s-pause", "user");
    for _ in 0..MAX_AUTO_RESUMES {
        em.event(crate::adapters::limit_hit(Some(resets_future), None));
        em.event(EventBody::TurnEnd { stop_reason: Some("error".into()), model: None });
    }
    let resets_past = now_ms() - AUTO_RESUME_DELAY_MS - 10_000;
    em.event(crate::adapters::limit_hit(Some(resets_past), Some("five_hour".into())));
    em.event(EventBody::TurnEnd { stop_reason: Some("error".into()), model: None });
    assert!(hub.info("s-pause").unwrap().auto_resume_paused.is_some());

    hub.auto_resume_action("s-pause", "restore").unwrap();
    let sent_now = hub.info("s-pause").unwrap();
    assert_eq!(sent_now.limit_hits, 0);
    assert!(sent_now.auto_resume.is_none());
    assert!(sent_now.auto_resume_paused.is_none());
    assert_eq!(limit_phases(&hub, "s-pause").last().map(String::as_str), Some("resumed:restored"));
    assert!(matches!(rx.try_recv(), Ok(AdapterCmd::Send(p)) if p.text == CONTINUE_EN));
    em.event(EventBody::TurnEnd { stop_reason: Some("end_turn".into()), model: None });

    // Dismiss hides the banner, while timeline restore still recovers via the store's rate-limit history
    for _ in 0..=MAX_AUTO_RESUMES {
        em.event(crate::adapters::limit_hit(Some(resets_future), Some("seven_day".into())));
        em.event(EventBody::TurnEnd { stop_reason: Some("error".into()), model: None });
    }
    assert!(hub.info("s-pause").unwrap().auto_resume_paused.is_some());
    hub.auto_resume_action("s-pause", "dismiss").unwrap();
    let dismissed = hub.info("s-pause").unwrap();
    assert!(dismissed.auto_resume_paused.is_none());
    assert_eq!(dismissed.limit_hits, MAX_AUTO_RESUMES + 1);

    hub.auto_resume_action("s-pause", "restore").unwrap();
    let after_dismiss_restore = hub.info("s-pause").unwrap();
    assert_eq!(after_dismiss_restore.limit_hits, 0);
    assert_eq!(
        after_dismiss_restore.auto_resume.as_ref().and_then(|a| a.limit.as_deref()),
        Some("seven_day")
    );

    // "now" also works directly from the paused state
    hub.cancel_resume("s-pause", "user");
    for _ in 0..=MAX_AUTO_RESUMES {
        em.event(crate::adapters::limit_hit(Some(resets_future), None));
        em.event(EventBody::TurnEnd { stop_reason: Some("error".into()), model: None });
    }
    assert!(hub.info("s-pause").unwrap().auto_resume_paused.is_some());
    hub.auto_resume_action("s-pause", "now").unwrap();
    let after_now = hub.info("s-pause").unwrap();
    assert_eq!(after_now.limit_hits, 0);
    assert!(after_now.auto_resume_paused.is_none());
    assert_eq!(limit_phases(&hub, "s-pause").last().map(String::as_str), Some("resumed:now"));
    assert!(matches!(rx.try_recv(), Ok(AdapterCmd::Send(p)) if p.text == CONTINUE_EN));
}

#[tokio::test]
async fn auto_resume_restore_after_user_cancel_and_manual_send_clears_tripped() {
    let hub = Hub::new(
        crate::store::Store::open_memory().unwrap(),
        DaemonSettings { session_auto_rename: Some(false), ..Default::default() },
    );
    let mut rx = live(&hub, "s-cancel", SessionMode::Structured, SessionStatus::Running, 0);
    let em = Emitter { hub: hub.clone(), sid: "s-cancel".into(), gen: 0 };

    let resets = now_ms() + 3_600_000;
    em.event(crate::adapters::limit_hit(Some(resets), Some("five_hour".into())));
    em.event(EventBody::TurnEnd { stop_reason: Some("error".into()), model: None });
    hub.auto_resume_action("s-cancel", "cancel").unwrap();
    assert_eq!(limit_phases(&hub, "s-cancel").last().map(String::as_str), Some("cancelled:user"));
    assert!(hub.info("s-cancel").unwrap().auto_resume.is_none());

    // Restore after manual cancellation re-arms countdown
    hub.auto_resume_action("s-cancel", "restore").unwrap();
    assert!(hub.info("s-cancel").unwrap().auto_resume.is_some());
    assert_eq!(limit_phases(&hub, "s-cancel").last().map(String::as_str), Some("scheduled:restored"));

    // Sending a manual message after cancelling makes that earlier episode non-recoverable
    hub.auto_resume_action("s-cancel", "cancel").unwrap();
    hub.send("s-cancel", "carry on", vec![], false, None).unwrap();
    assert!(matches!(rx.try_recv(), Ok(AdapterCmd::Send(p)) if p.text == "carry on"));
    assert!(hub.auto_resume_action("s-cancel", "restore").is_err());
    em.event(EventBody::TurnEnd { stop_reason: Some("end_turn".into()), model: None });

    // Once tripped past MAX_AUTO_RESUMES, a manual user message resets limit_hits so future hits auto-resume
    for _ in 0..=MAX_AUTO_RESUMES {
        em.event(crate::adapters::limit_hit(Some(resets), None));
        em.event(EventBody::TurnEnd { stop_reason: Some("error".into()), model: None });
    }
    assert!(hub.info("s-cancel").unwrap().auto_resume_paused.is_some());
    assert_eq!(hub.info("s-cancel").unwrap().limit_hits, MAX_AUTO_RESUMES + 1);

    hub.send("s-cancel", "manual nudge", vec![], false, None).unwrap();
    assert!(matches!(rx.try_recv(), Ok(AdapterCmd::Send(p)) if p.text == "manual nudge"));
    let cleared = hub.info("s-cancel").unwrap();
    assert!(cleared.auto_resume_paused.is_none());
    assert_eq!(cleared.limit_hits, 0);

    em.event(crate::adapters::limit_hit(Some(resets), None));
    em.event(EventBody::TurnEnd { stop_reason: Some("error".into()), model: None });
    assert!(hub.info("s-cancel").unwrap().auto_resume.is_some());
}

#[tokio::test]
async fn auto_resume_max_hits_setting_and_account_switch_reset() {
    let settings = DaemonSettings {
        auto_resume_max_hits: Some(5),
        ..Default::default()
    };
    let hub = Hub::new(crate::store::Store::open_memory().unwrap(), settings);
    let _rx = live(&hub, "s-thresh", SessionMode::Structured, SessionStatus::Running, 0);
    let em = Emitter { hub: hub.clone(), sid: "s-thresh".into(), gen: 0 };
    let resets = now_ms() + 3_600_000;

    // 5 hits schedule normally; 6th hit pauses
    for i in 1..=5 {
        em.event(crate::adapters::limit_hit(Some(resets), None));
        em.event(EventBody::TurnEnd { stop_reason: Some("error".into()), model: None });
        let info = hub.info("s-thresh").unwrap();
        assert_eq!(info.limit_hits, i);
        assert!(info.auto_resume.is_some(), "hit {i} should still schedule");
        assert!(info.auto_resume_paused.is_none());
    }
    em.event(crate::adapters::limit_hit(Some(resets), None));
    em.event(EventBody::TurnEnd { stop_reason: Some("error".into()), model: None });
    assert!(hub.info("s-thresh").unwrap().auto_resume.is_none());
    assert_eq!(hub.info("s-thresh").unwrap().auto_resume_paused.as_ref().map(|p| p.hits), Some(6));

    // Preserved when update_settings_with omits autoResumeMaxHits, and 0 disables repeated pause
    let (old, new) = hub
        .update_settings_with(json!({ "autoResume": true }), |_| Ok(()))
        .unwrap();
    assert_eq!(old.auto_resume_max_hits, Some(5));
    assert_eq!(new.auto_resume_max_hits, Some(5));

    hub.update_settings_with(json!({ "autoResume": true, "autoResumeMaxHits": 0 }), |_| Ok(()))
        .unwrap();
    em.event(crate::adapters::limit_hit(Some(resets), None));
    em.event(EventBody::TurnEnd { stop_reason: Some("error".into()), model: None });
    assert!(hub.info("s-thresh").unwrap().auto_resume.is_some());
    assert!(hub.info("s-thresh").unwrap().auto_resume_paused.is_none());

    // Switching accounts clears auto_resume_paused and resets limit_hits
    let (ahub, accounts, _tmp) = claude_key_hub();
    let acc_a = accounts
        .save(crate::accounts::SaveAccountRequest { agent: AgentId::builtin("claude"),
id: None,
            label: Some("Key A".into()),
            auth_kind: Some(AccountAuthKind::ApiKey),
            allow_auto_failover: Some(false),
            priority: None,
            api_config: Some(ApiKeyConfig { api_key: "sk-ant-a".into(), ..Default::default() }),
            verified_identity: None,
            activate: false,
        })
        .unwrap();
    let acc_b = accounts
        .save(crate::accounts::SaveAccountRequest { agent: AgentId::builtin("claude"),
id: None,
            label: Some("Key B".into()),
            auth_kind: Some(AccountAuthKind::ApiKey),
            allow_auto_failover: Some(false),
            priority: None,
            api_config: Some(ApiKeyConfig { api_key: "sk-ant-b".into(), ..Default::default() }),
            verified_identity: None,
            activate: false,
        })
        .unwrap();
    let _arx = live(&ahub, "s-acc", SessionMode::Structured, SessionStatus::Running, 0);
    {
        let rt = ahub.get("s-acc").unwrap();
        let mut i = rt.info.lock().unwrap();
        i.tool = ToolKind::Claude;
        i.account_id = Some(acc_a.id.clone());
        i.account_label = Some(acc_a.label.clone());
    }
    let aem = Emitter { hub: ahub.clone(), sid: "s-acc".into(), gen: 0 };
    for _ in 0..=MAX_AUTO_RESUMES {
        aem.event(crate::adapters::limit_hit(Some(resets), None));
        aem.event(EventBody::TurnEnd { stop_reason: Some("error".into()), model: None });
    }
    assert!(ahub.info("s-acc").unwrap().auto_resume_paused.is_some());
    let switched = ahub.switch_session_account("s-acc", &acc_b.id, Some("manual"), false).unwrap();
    assert!(switched.auto_resume_paused.is_none());
    assert_eq!(switched.limit_hits, 0);
}

#[tokio::test]
async fn browser_session_container_lifecycle_and_copilot_sharing() {
    let dir = tempfile::tempdir().unwrap();
    let fake_chrome = dir.path().join(if cfg!(windows) { "chrome.exe" } else { "chrome" });
    std::fs::write(&fake_chrome, b"").unwrap();
    let mut settings = DaemonSettings::default();
    settings.browser.executable_path = Some(fake_chrome.to_string_lossy().into_owned());
    // The Copilot side chat runs claude; point it at a stub so the test doesn't need claude installed
    let fake_claude = dir.path().join("claude");
    std::fs::write(&fake_claude, b"").unwrap();
    settings.tools.insert(
        "claude".into(),
        yi_proto::ToolOverride {
            command: fake_claude.display().to_string(),
            ..Default::default()
        },
    );
    let hub = Hub::new(crate::store::Store::open_memory().unwrap(), settings);

    // 1. Creating a Browser session always defaults to Native engine and creates a persistent container
    let s1 = hub
        .create(CreateParams {
            tool: "browser".into(),
            cwd: String::new(),
            browser_profile_name: Some("测试账号 A".into()),
            browser_color: Some("blue".into()),
            browser_url: Some("https://admin.example.com".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(s1.tool, ToolKind::Browser);
    assert_eq!(s1.status, SessionStatus::Idle);
    let m1 = s1.browser.as_ref().expect("browser meta");
    assert_eq!(m1.engine, BrowserEngine::Native);
    assert_eq!(m1.profile_name, "测试账号 A");
    assert_eq!(m1.color, "blue");
    assert_eq!(m1.tabs.len(), 1);
    assert_eq!(m1.tabs[0].url, "https://admin.example.com");

    // 2. Copilot side chat is refused while Browser session is in Native mode
    let err = hub
        .create(CreateParams {
            tool: "claude".into(),
            cwd: dir.path().display().to_string(),
            parent_id: Some(s1.id.clone()),
            side_chat: true,
            browser_use: true,
            ..Default::default()
        })
        .unwrap_err();
    assert!(err.to_string().contains("Host Chrome (CDP)"), "{err}");

    // 3. Switch to CDP mode, create Copilot side chat sharing the container Slot
    let s1_cdp = hub
        .update_browser_session(&s1.id, &json!({ "engine": "cdp" }))
        .await
        .unwrap();
    assert_eq!(s1_cdp.browser.as_ref().unwrap().engine, BrowserEngine::Cdp);
    assert!(hub.browsers.enabled(&s1.id));

    let copilot = hub
        .create(CreateParams {
            tool: "claude".into(),
            cwd: dir.path().display().to_string(),
            parent_id: Some(s1.id.clone()),
            side_chat: true,
            browser_use: true,
            ..Default::default()
        })
        .unwrap();
    assert!(copilot.browser_use);
    assert!(hub.browsers.enabled(&copilot.id));
    let digest = hub.side_context_digest(&s1.id);
    assert!(digest.contains("测试账号 A"), "{digest}");
    assert!(digest.contains("https://admin.example.com"), "{digest}");

    // 4. Switching back to Native disables CDP slot & copilot browser_use without deleting the container
    let s1_native = hub
        .update_browser_session(&s1.id, &json!({ "engine": "native" }))
        .await
        .unwrap();
    assert_eq!(s1_native.browser.as_ref().unwrap().engine, BrowserEngine::Native);
    assert!(!hub.browsers.enabled(&s1.id));
    assert!(!hub.browsers.enabled(&copilot.id));
    assert!(!hub.info(&copilot.id).unwrap().browser_use);

    // 5. Profile metadata update syncs to referencing sessions; deleting session with delete_profile=false keeps profile
    let updated_prof = hub
        .update_browser_profile(&m1.profile_id, &json!({ "name": "生产环境", "color": "orange" }))
        .unwrap();
    assert_eq!(updated_prof.profile.name, "生产环境");
    assert_eq!(hub.info(&s1.id).unwrap().browser.unwrap().profile_name, "生产环境");

    // Clone & share checks
    let s2 = hub
        .create(CreateParams {
            tool: "browser".into(),
            cwd: dir.path().display().to_string(),
            browser_clone_from: Some(m1.profile_id.clone()),
            browser_profile_name: Some("克隆账号".into()),
            ..Default::default()
        })
        .unwrap();
    let p2_id = s2.browser.as_ref().unwrap().profile_id.clone();
    assert_ne!(p2_id, m1.profile_id);

    hub.delete_with_opts(&s1.id, false).unwrap();
    assert!(hub.store.get_browser_profile(&m1.profile_id).unwrap().is_some());
    hub.delete_browser_profile(&m1.profile_id, false).await.unwrap();
    assert!(hub.store.get_browser_profile(&m1.profile_id).unwrap().is_none());

    hub.delete_with_opts(&s2.id, true).unwrap();
    assert!(hub.store.get_browser_profile(&p2_id).unwrap().is_none());
}

#[tokio::test]
async fn browser_session_remote_peer_enforces_cdp_only() {
    let dir = tempfile::tempdir().unwrap();
    let fake_chrome = dir.path().join(if cfg!(windows) { "chrome.exe" } else { "chrome" });
    std::fs::write(&fake_chrome, b"").unwrap();
    let mut settings = DaemonSettings::default();
    settings.browser.executable_path = Some(fake_chrome.to_string_lossy().into_owned());
    let hub = Hub::new(crate::store::Store::open_memory().unwrap(), settings);

    // Explicit CDP initial engine succeeds directly
    let remote_s = hub
        .create(CreateParams {
            tool: "browser".into(),
            cwd: String::new(),
            browser_engine: Some(BrowserEngine::Cdp),
            browser_profile_name: Some("Remote Account".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(remote_s.browser.as_ref().unwrap().engine, BrowserEngine::Cdp);

    // Remote peer cannot switch back to Native
    let err = hub
        .update_browser_session_for_peer(&remote_s.id, &json!({ "engine": "native" }), false)
        .await
        .unwrap_err();
    let app_err = err.downcast_ref::<yi_proto::AppError>().expect("AppError");
    assert_eq!(app_err.detail.as_ref().map(|d| d.key.as_str()), Some("browser.remoteNativeUnsupported"));

    // Remote peer can still update tabs/title on a legacy Native session without specifying engine
    let legacy_s = hub
        .create(CreateParams {
            tool: "browser".into(),
            cwd: String::new(),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(legacy_s.browser.as_ref().unwrap().engine, BrowserEngine::Native);
    let saved_tabs = hub
        .update_browser_session_for_peer(
            &legacy_s.id,
            &json!({ "tabs": [{ "id": "tab-1", "url": "https://example.com", "title": "Example" }], "activeTab": "tab-1" }),
            false,
        )
        .await
        .unwrap();
    assert_eq!(saved_tabs.browser.as_ref().unwrap().tabs[0].url, "https://example.com");

    // Remote peer can upgrade a legacy Native session to CDP
    let upgraded = hub
        .update_browser_session_for_peer(&legacy_s.id, &json!({ "engine": "cdp" }), false)
        .await
        .unwrap();
    assert_eq!(upgraded.browser.as_ref().unwrap().engine, BrowserEngine::Cdp);

    // Local peer retains dual mode and can still switch back to Native
    let local_native = hub
        .update_browser_session_for_peer(&upgraded.id, &json!({ "engine": "native" }), true)
        .await
        .unwrap();
    assert_eq!(local_native.browser.as_ref().unwrap().engine, BrowserEngine::Native);
}

#[tokio::test]
async fn silent_batch_import_preserves_timestamps_dedups_and_spawns_zero_processes() {
    let hub = Hub::new(Store::open_memory().unwrap(), DaemonSettings::default());
    let orig_ts = 1_700_000_123_456i64;
    let resp = hub
        .import_history(
            vec![
                HistoryImportItem {
                    agent: None,
                    tool: ToolKind::Claude,
                    id: "ext-claude-1".into(),
                    cwd: std::env::temp_dir().display().to_string(),
                    title: Some("Old CLI session".into()),
                    updated_at: Some(orig_ts),
                    mode: None,
                    account_id: None,
                },
                HistoryImportItem {
                    agent: None,
                    tool: ToolKind::Cursor,
                    id: "ext-cursor-1".into(),
                    cwd: std::env::temp_dir().display().to_string(),
                    title: Some("Cursor session".into()),
                    updated_at: Some(orig_ts + 5000),
                    mode: None,
                    account_id: None,
                },
                // Duplicate within same batch must deduplicate idempotently
                HistoryImportItem {
                    agent: None,
                    tool: ToolKind::Claude,
                    id: "ext-claude-1".into(),
                    cwd: std::env::temp_dir().display().to_string(),
                    title: Some("Old CLI session".into()),
                    updated_at: Some(orig_ts),
                    mode: None,
                    account_id: None,
                },
            ],
            false,
        )
        .await;

    assert_eq!(resp.imported, 2);
    assert_eq!(resp.skipped, 1);
    assert_eq!(resp.failed, 0);
    assert_eq!(resp.results.len(), 3);
    assert_eq!(resp.results[0].session_id, resp.results[2].session_id);
    assert!(resp.results[2].already_existed);

    let info = hub.info(&resp.results[0].session_id).unwrap();
    assert_eq!(info.status, SessionStatus::Exited);
    assert_eq!(info.created_at, orig_ts);
    assert_eq!(info.updated_at, orig_ts);
    assert_eq!(info.external_id.as_deref(), Some("ext-claude-1"));

    let imported_map = hub.imported_external_ids();
    assert_eq!(
        imported_map.get(&("claude".into(), "ext-claude-1".into())).map(String::as_str),
        Some(info.id.as_str())
    );
    assert_eq!(
        imported_map.get(&("cursor".into(), "ext-cursor-1".into())).map(String::as_str),
        Some(resp.results[1].session_id.as_str())
    );
}

#[tokio::test]
async fn concurrent_import_and_create_dedup_by_tool_and_external_id() {
    let hub = Hub::new(Store::open_memory().unwrap(), DaemonSettings::default());
    let dir = std::env::temp_dir().display().to_string();
    let item = HistoryImportItem {
        agent: None,
        tool: ToolKind::Claude,
        id: "concurrent-ext-1".into(),
        cwd: dir.clone(),
        title: Some("Concurrent session".into()),
        updated_at: Some(1_700_000_555_000),
        mode: None,
        account_id: None,
    };
    let (r1, r2) = tokio::join!(
        hub.import_history(vec![item.clone()], false),
        hub.import_history(vec![item], false),
    );
    assert_eq!(r1.failed + r2.failed, 0);
    assert_eq!(r1.results[0].session_id, r2.results[0].session_id);
    assert_ne!(r1.results[0].already_existed, r2.results[0].already_existed);
    assert_eq!(hub.list().len(), 1);
}

#[tokio::test]
async fn import_launch_failure_rolls_back_session_instead_of_leaving_starting() {
    let hub = Hub::new(Store::open_memory().unwrap(), DaemonSettings::default());
    hub.fail_next_spec_for.store(true, Ordering::Release);
    let resp = hub
        .import_history(
            vec![HistoryImportItem {
                agent: None,
                tool: ToolKind::Claude,
                id: "ext-missing-tool".into(),
                cwd: std::env::temp_dir().display().to_string(),
                title: Some("Should rollback".into()),
                updated_at: Some(1_700_000_777_000),
                mode: None,
                account_id: None,
            }],
            true,
        )
        .await;
    assert_eq!(resp.imported, 0);
    assert_eq!(resp.failed, 1);
    assert!(resp.results[0].error.is_some());
    assert!(hub.list().is_empty(), "rolled back session should not stay in hub");
    assert!(hub.store.load_sessions().unwrap().is_empty(), "rolled back session should not stay in SQLite");
    assert!(hub.imported_external_ids().is_empty());

    // Subsequent retry must attempt import cleanly rather than returning already_existed
    let resp_silent = hub
        .import_history(
            vec![HistoryImportItem {
                agent: None,
                tool: ToolKind::Claude,
                id: "ext-missing-tool".into(),
                cwd: std::env::temp_dir().display().to_string(),
                title: Some("Retry silently".into()),
                updated_at: Some(1_700_000_777_000),
                mode: None,
                account_id: None,
            }],
            false,
        )
        .await;
    assert_eq!(resp_silent.imported, 1);
    assert!(!resp_silent.results[0].already_existed);
}

#[tokio::test]
async fn silent_imported_acp_session_requires_replay_while_offline_imported_does_not() {
    let hub = Hub::new(Store::open_memory().unwrap(), DaemonSettings::default());
    let resp = hub
        .import_history(
            vec![HistoryImportItem {
                agent: None,
                tool: ToolKind::Cursor,
                id: "ext-cursor-replay".into(),
                cwd: std::env::temp_dir().display().to_string(),
                title: Some("Cursor ACP".into()),
                updated_at: Some(1_700_000_888_000),
                mode: None,
                account_id: None,
            }],
            false,
        )
        .await;
    let acp_info = hub.info(&resp.results[0].session_id).unwrap();
    assert!(hub.needs_history_replay(&acp_info));

    let offline_info = SessionInfo {
        agent: Some(AgentId::builtin("claude")),
        tool: ToolKind::Claude,
        last_seq: 4,
        ..acp_info
    };
    assert!(!hub.needs_history_replay(&offline_info));
}

#[test]
fn codex_session_commands_cached_per_cwd_and_account() {
    let tmp = tempfile::tempdir().unwrap();
    let (base, home) = (tmp.path().join("yi-base"), tmp.path().join("home"));
    std::fs::create_dir_all(&base).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let accounts = Arc::new(crate::accounts::test_manager(base, home));
    let hub = Hub::with_accounts(Store::open_memory().unwrap(), DaemonSettings::default(), accounts.clone());
    let mk_acc = |label: &str| {
        accounts
            .save(crate::accounts::SaveAccountRequest {
                agent: AgentId::builtin("codex"),
                id: None,
                label: Some(label.into()),
                auth_kind: Some(AccountAuthKind::ApiKey),
                allow_auto_failover: None,
                priority: None,
                api_config: Some(ApiKeyConfig {
                    api_key: format!("sk-{label}"),
                    ..Default::default()
                }),
                verified_identity: None,
                activate: false,
            })
            .unwrap()
            .id
    };
    let acc1 = mk_acc("acc-1");
    let acc2 = mk_acc("acc-2");

    let mut _rxs = Vec::new();
    let mut mk = |sid: &str, cwd: &str, acc: &str, running: bool| {
        let rx = live(&hub, sid, SessionMode::Structured, SessionStatus::Idle, 100);
        let rt = hub.get(sid).unwrap();
        {
            let mut i = rt.info.lock().unwrap();
            i.tool = ToolKind::Codex;
            i.cwd = cwd.into();
            i.account_id = Some(acc.to_string());
        }
        {
            let mut proc = rt.proc.lock().unwrap();
            proc.launched_account = Some(acc.to_string());
            if !running {
                proc.cmd = None;
            }
        }
        if running {
            _rxs.push(rx);
        }
    };
    mk("c1", "/repo-a", &acc1, true);
    mk("c2", "/repo-b", &acc1, true);
    mk("c3", "/repo-a", &acc2, true);
    mk("c1-cold", "/repo-a", &acc1, false);

    let em1 = Emitter { hub: hub.clone(), sid: "c1".into(), gen: 0 };
    em1.commands(vec![SlashCommand {
        name: "repo-a-skill".into(),
        description: "A".into(),
        hint: String::new(),
        kind: Some("skill".into()),
        display_name: None,
        scope: Some("repo".into()),
    }]);
    let em2 = Emitter { hub: hub.clone(), sid: "c2".into(), gen: 0 };
    em2.commands(vec![SlashCommand {
        name: "repo-b-skill".into(),
        description: "B".into(),
        hint: String::new(),
        kind: Some("skill".into()),
        display_name: None,
        scope: Some("repo".into()),
    }]);

    assert_eq!(hub.session_commands("c1").unwrap()[0].name, "repo-a-skill");
    assert_eq!(hub.session_commands("c2").unwrap()[0].name, "repo-b-skill");
    // Same cwd + account reuses the cached list when proc.commands is empty
    assert_eq!(hub.session_commands("c1-cold").unwrap()[0].name, "repo-a-skill");
    // Different account on same cwd must not leak repo-a/acc-1's cache; falls back to built-in commands
    let c3_cmds = hub.session_commands("c3").unwrap();
    assert!(!c3_cmds.iter().any(|c| c.name == "repo-a-skill"));
    assert!(c3_cmds.iter().any(|c| c.name == "compact"));
}

#[test]
fn codex_deliver_treats_skills_as_regular_turns_not_slash_commands() {
    let (hub, _accounts, _tmp) = claude_key_hub();
    let mut rx = live(&hub, "cx-1", SessionMode::Structured, SessionStatus::Idle, 100);
    let rt = hub.get("cx-1").unwrap();
    let info = {
        let mut i = rt.info.lock().unwrap();
        i.tool = ToolKind::Codex;
        i.clone()
    };
    let expected_fp = hub.session_launch_fingerprint(&hub.settings.read().unwrap(), &info, false, None);
    rt.proc.lock().unwrap().mcp_fingerprint = expected_fp;

    // Built-in /compact keeps pending_handoff deferred
    rt.turn.lock().unwrap().pending_handoff = Some("<yi-account-handoff>digest</yi-account-handoff>".into());
    hub.send("cx-1", "/compact", vec![], false, None).unwrap();
    let sent_compact = match rx.try_recv().unwrap() {
        AdapterCmd::Send(p) => p.text,
        other => panic!("expected Send, got {other:?}"),
    };
    assert_eq!(sent_compact, "/compact");
    assert!(rt.turn.lock().unwrap().pending_handoff.is_some());

    // /<skill-name> consumes pending_handoff like a normal user turn
    hub.emit("cx-1", 0, EventBody::TurnEnd { stop_reason: Some("completed".into()), model: None });
    hub.send("cx-1", "/my-skill run check", vec![], false, None).unwrap();
    let sent_skill = match rx.try_recv().unwrap() {
        AdapterCmd::Send(p) => p.text,
        other => panic!("expected Send, got {other:?}"),
    };
    assert!(sent_skill.contains("<yi-account-handoff>digest</yi-account-handoff>"), "{sent_skill}");
    assert!(sent_skill.ends_with("/my-skill run check"), "{sent_skill}");
    assert!(rt.turn.lock().unwrap().pending_handoff.is_none());
}

#[test]
fn non_codex_command_cache_isolates_cwd_and_account_with_cold_skill_fallback() {
    let tmp = tempfile::tempdir().unwrap();
    let (base, home) = (tmp.path().join("yi-base"), tmp.path().join("home"));
    let repo_a = tmp.path().join("repo-a");
    let repo_b = tmp.path().join("repo-b");
    std::fs::create_dir_all(&base).unwrap();
    std::fs::create_dir_all(repo_a.join(".git")).unwrap();
    std::fs::create_dir_all(repo_b.join(".git")).unwrap();

    let k_user = home.join(".kiro/skills/user-kiro/SKILL.md");
    let k_b = repo_b.join(".kiro/skills/repo-b-only/SKILL.md");
    std::fs::create_dir_all(k_user.parent().unwrap()).unwrap();
    std::fs::create_dir_all(k_b.parent().unwrap()).unwrap();
    std::fs::write(&k_user, "---\nname: user-kiro\ndescription: User Kiro\n---\n").unwrap();
    std::fs::write(&k_b, "---\nname: repo-b-only\ndescription: Repo B Kiro\n---\n").unwrap();

    let accounts = Arc::new(crate::accounts::test_manager(base, home));
    let hub = Hub::with_accounts(Store::open_memory().unwrap(), DaemonSettings::default(), accounts.clone());
    let mk_claude_acc = |label: &str| {
        accounts
            .save(crate::accounts::SaveAccountRequest {
label: Some(label.into()),
                auth_kind: Some(AccountAuthKind::ApiKey),
                api_config: Some(ApiKeyConfig { api_key: format!("sk-{label}"), ..Default::default() }),
                ..crate::accounts::SaveAccountRequest::for_agent(AgentId::builtin("claude"))
            })
            .unwrap()
            .id
    };
    let acc1 = mk_claude_acc("c1");
    let acc2 = mk_claude_acc("c2");

    let mut _rxs = Vec::new();
    let mut mk = |sid: &str, tool: ToolKind, cwd: &Path, acc: Option<&str>, running: bool| {
        let rx = live(&hub, sid, SessionMode::Structured, SessionStatus::Idle, 100);
        let rt = hub.get(sid).unwrap();
        {
            let mut i = rt.info.lock().unwrap();
            i.tool = tool;
            i.cwd = cwd.to_string_lossy().into_owned();
            i.account_id = acc.map(str::to_string);
        }
        {
            let mut proc = rt.proc.lock().unwrap();
            proc.launched_account = acc.map(str::to_string);
            if !running {
                proc.cmd = None;
            }
        }
        if running {
            _rxs.push(rx);
        }
    };

    mk("cl-a1", ToolKind::Claude, &repo_a, Some(&acc1), true);
    mk("cl-a1-cold", ToolKind::Claude, &repo_a, Some(&acc1), false);
    mk("cl-b1", ToolKind::Claude, &repo_b, Some(&acc1), false);
    mk("cl-a2", ToolKind::Claude, &repo_a, Some(&acc2), false);
    mk("kiro-cold-a", ToolKind::Kiro, &repo_a, None, false);
    mk("kiro-cold-b", ToolKind::Kiro, &repo_b, None, false);

    Emitter { hub: hub.clone(), sid: "cl-a1".into(), gen: 0 }.commands(vec![SlashCommand {
        name: "only-in-a".into(),
        description: "Repo A".into(),
        hint: String::new(),
        kind: Some("skill".into()),
        display_name: None,
        scope: Some("repo".into()),
    }]);

    assert_eq!(hub.session_commands("cl-a1-cold").unwrap()[0].name, "only-in-a");
    assert!(hub.session_commands("cl-b1").unwrap().is_empty(), "Repo A cache must not leak to Repo B");
    assert!(hub.session_commands("cl-a2").unwrap().is_empty(), "acc1 cache must not leak to acc2");

    let kiro_a = hub.session_commands("kiro-cold-a").unwrap();
    assert_eq!(kiro_a.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), vec!["user-kiro"]);
    let kiro_b = hub.session_commands("kiro-cold-b").unwrap();
    assert_eq!(
        kiro_b.iter().map(|c| (c.name.as_str(), c.kind.as_deref(), c.scope.as_deref())).collect::<Vec<_>>(),
        vec![("repo-b-only", Some("skill"), Some("repo")), ("user-kiro", Some("skill"), Some("user"))]
    );

    // Persisted probe commands survive across repositories and merge cleanly with live repo skills,
    // without polluting `is_skill_invocation` or leaking host user skills into SQLite.
    hub.save_probed_tool_commands(
        &AgentId::builtin("kiro"),
        &[
            SlashCommand { name: "plan".into(), description: "Plan".into(), hint: String::new(), kind: None, display_name: None, scope: None },
            SlashCommand { name: "bundled-sys".into(), description: "Sys".into(), hint: String::new(), kind: Some("skill".into()), display_name: None, scope: Some("system".into()) },
            SlashCommand { name: "user-kiro".into(), description: "User".into(), hint: String::new(), kind: None, display_name: None, scope: None },
            SlashCommand { name: "mcp__srv__tool".into(), description: "MCP".into(), hint: String::new(), kind: None, display_name: None, scope: None },
        ],
        None,
    );
    let stored_kiro = hub.store.load_tool_commands("kiro").unwrap();
    assert_eq!(
        stored_kiro.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
        vec!["plan", "bundled-sys"],
        "user skill and mcp__* prompt must be filtered before persisting"
    );
    let kiro_b_merged = hub.session_commands("kiro-cold-b").unwrap();
    assert_eq!(
        kiro_b_merged.iter().map(|c| (c.name.as_str(), c.kind.as_deref(), c.scope.as_deref())).collect::<Vec<_>>(),
        vec![
            ("plan", None, None),
            ("bundled-sys", Some("skill"), Some("system")),
            ("repo-b-only", Some("skill"), Some("repo")),
            ("user-kiro", Some("skill"), Some("user")),
        ]
    );
    let rt_b = hub.get("kiro-cold-b").unwrap();
    let info_b = rt_b.info.lock().unwrap().clone();
    assert!(hub.is_skill_invocation(&rt_b, &info_b, "/repo-b-only run"));
    assert!(!hub.is_skill_invocation(&rt_b, &info_b, "/plan run"));

    // Stopped sessions with retained `ProcessRt::commands` also get cleared on invalidation,
    // while active running sessions keep their live commands.
    mk("kiro-stopped-stale", ToolKind::Kiro, &repo_a, None, true);
    Emitter { hub: hub.clone(), sid: "kiro-stopped-stale".into(), gen: 0 }.commands(vec![
        SlashCommand {
            name: "stale-cmd".into(),
            description: "Old CLI command".into(),
            hint: String::new(),
            kind: None,
            display_name: None,
            scope: None,
        },
    ]);
    // Simulate natural process exit where `proc.cmd` becomes `None` while `proc.commands` remains populated.
    hub.get("kiro-stopped-stale").unwrap().proc.lock().unwrap().cmd = None;
    assert_eq!(
        hub.session_commands("kiro-stopped-stale").unwrap().iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
        vec!["stale-cmd"]
    );
    mk("kiro-live", ToolKind::Kiro, &repo_a, None, true);
    Emitter { hub: hub.clone(), sid: "kiro-live".into(), gen: 0 }.commands(vec![
        SlashCommand {
            name: "live-cmd".into(),
            description: "Running process command".into(),
            hint: String::new(),
            kind: None,
            display_name: None,
            scope: None,
        },
    ]);

    // Invalidating clears persisted, in-memory, and stopped-session commands for the agent
    hub.invalidate_tool_commands("kiro");
    assert!(hub.store.load_tool_commands("kiro").unwrap().is_empty());
    let kiro_a_after = hub.session_commands("kiro-cold-a").unwrap();
    assert_eq!(kiro_a_after.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), vec!["user-kiro"]);
    assert_eq!(
        hub.session_commands("kiro-stopped-stale").unwrap().iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
        vec!["user-kiro"],
        "stopped session must drop stale ProcessRt::commands after invalidation"
    );
    assert_eq!(
        hub.session_commands("kiro-live").unwrap().iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
        vec!["live-cmd"],
        "running session must retain its live ProcessRt::commands"
    );
}

#[test]
fn non_codex_deliver_keeps_checkpoints_for_skills_while_deferring_handoff() {
    let tmp = tempfile::tempdir().unwrap();
    let (base, home) = (tmp.path().join("yi-base"), tmp.path().join("home"));
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&base).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&repo).unwrap();
    let run = |a: &[&str]| {
        let st = std::process::Command::new("git")
            .args(a)
            .current_dir(&repo)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .status()
            .unwrap();
        assert!(st.success(), "{a:?}");
    };
    run(&["init", "-q", "-b", "main"]);
    run(&["config", "user.email", "t@t"]);
    run(&["config", "user.name", "t"]);
    std::fs::write(repo.join("f.txt"), "v0\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "init"]);

    let accounts = Arc::new(crate::accounts::test_manager(base, home));
    let hub = Hub::with_accounts(Store::open_memory().unwrap(), DaemonSettings::default(), accounts);
    let sid = "00000000-0000-4000-8000-000000000077";
    let mut rx = live(&hub, sid, SessionMode::Structured, SessionStatus::Idle, 100);
    let rt = hub.get(sid).unwrap();
    let info = {
        let mut i = rt.info.lock().unwrap();
        i.tool = ToolKind::Kiro;
        i.cwd = repo.to_string_lossy().into_owned();
        i.clone()
    };
    let expected_fp = hub.session_launch_fingerprint(&hub.settings.read().unwrap(), &info, false, None);
    rt.proc.lock().unwrap().mcp_fingerprint = expected_fp;
    Emitter { hub: hub.clone(), sid: sid.into(), gen: 0 }.commands(vec![
        SlashCommand { name: "compact".into(), description: "Compact".into(), hint: String::new(), kind: None, display_name: None, scope: None },
        SlashCommand { name: "deploy-app".into(), description: "Deploy".into(), hint: String::new(), kind: Some("skill".into()), display_name: None, scope: Some("repo".into()) },
    ]);

    // /compact: skips checkpoint and keeps pending_handoff deferred
    rt.turn.lock().unwrap().pending_handoff = Some("<yi-account-handoff>digest</yi-account-handoff>".into());
    hub.send(sid, "/compact", vec![], false, None).unwrap();
    let sent_cmp = match rx.try_recv().unwrap() {
        AdapterCmd::Send(p) => p.text,
        other => panic!("expected Send, got {other:?}"),
    };
    assert_eq!(sent_cmp, "/compact");
    assert!(rt.turn.lock().unwrap().active_checkpoint.is_none());
    assert!(rt.turn.lock().unwrap().pending_handoff.is_some());

    // /<skill>: captures git checkpoint, keeps leading `/` at byte 0 while deferring pending_handoff,
    // and appends the first-turn <yi-session-naming> hint after the skill text when the session is still auto-titled.
    hub.emit(sid, 0, EventBody::TurnEnd { stop_reason: Some("end_turn".into()), model: None });
    hub.send(sid, "/deploy-app prod", vec![], false, None).unwrap();
    let sent_sk = match rx.try_recv().unwrap() {
        AdapterCmd::Send(p) => p.text,
        other => panic!("expected Send, got {other:?}"),
    };
    assert!(sent_sk.starts_with("/deploy-app prod\n\n<yi-session-naming>"), "{sent_sk}");
    assert!(sent_sk.ends_with("</yi-session-naming>"), "{sent_sk}");
    assert!(rt.turn.lock().unwrap().active_checkpoint.is_some(), "skill invocation must track checkpoint");
    assert!(rt.turn.lock().unwrap().pending_handoff.is_some(), "non-Codex /skill must keep leading / before handoff");

    // Subsequent /<skill> turn once the one-shot naming hint was already sent stays untouched
    hub.emit(sid, 0, EventBody::TurnEnd { stop_reason: Some("end_turn".into()), model: None });
    hub.send(sid, "/deploy-app staging", vec![], false, None).unwrap();
    let sent_sk2 = match rx.try_recv().unwrap() {
        AdapterCmd::Send(p) => p.text,
        other => panic!("expected Send, got {other:?}"),
    };
    assert_eq!(sent_sk2, "/deploy-app staging");
}

#[test]
fn session_commands_and_skill_check_invalidate_on_account_switch_and_worktree_cwd_change() {
    let tmp = tempfile::tempdir().unwrap();
    let (base, home) = (tmp.path().join("yi-base"), tmp.path().join("home"));
    let repo = tmp.path().join("repo-main");
    let wt = tmp.path().join("repo-wt");
    std::fs::create_dir_all(&base).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&wt).unwrap();

    // 1. ProcessRt::retire_cmd clears commands/commands_key even when proc.cmd is None
    let mut rt_unit = ProcessRt::new();
    rt_unit.commands.push(SlashCommand {
        name: "stale".into(),
        description: "desc".into(),
        hint: String::new(),
        kind: Some("skill".into()),
        display_name: None,
        scope: Some("user".into()),
    });
    rt_unit.commands_key = Some("claude|/repo|acc1".into());
    assert!(rt_unit.retire_cmd().is_none());
    assert_eq!(rt_unit.generation, 0);
    assert!(rt_unit.commands.is_empty());
    assert!(rt_unit.commands_key.is_none());

    let accounts = Arc::new(crate::accounts::test_manager(base, home));
    let hub = Hub::with_accounts(Store::open_memory().unwrap(), DaemonSettings::default(), accounts.clone());
    let mk_claude_acc = |label: &str| {
        accounts
            .save(crate::accounts::SaveAccountRequest {
label: Some(label.into()),
                auth_kind: Some(AccountAuthKind::ApiKey),
                api_config: Some(ApiKeyConfig { api_key: format!("sk-{label}"), ..Default::default() }),
                ..crate::accounts::SaveAccountRequest::for_agent(AgentId::builtin("claude"))
            })
            .unwrap()
            .id
    };
    let acc1 = mk_claude_acc("acc1");
    let acc2 = mk_claude_acc("acc2");
    accounts.activate(&AgentId::builtin("claude"), &acc1).unwrap();

    let _rx = live(&hub, "s-cmd", SessionMode::Structured, SessionStatus::Idle, 100);
    let rt = hub.get("s-cmd").unwrap();
    {
        let mut i = rt.info.lock().unwrap();
        i.tool = ToolKind::Claude;
        i.cwd = repo.to_string_lossy().into_owned();
        i.account_id = Some(acc1.clone());
    }
    rt.proc.lock().unwrap().launched_account = Some(acc1.clone());
    Emitter { hub: hub.clone(), sid: "s-cmd".into(), gen: 0 }.commands(vec![SlashCommand {
        name: "acc1-only-skill".into(),
        description: "Acc1".into(),
        hint: String::new(),
        kind: Some("skill".into()),
        display_name: None,
        scope: Some("user".into()),
    }]);

    // Simulate process exit (emit.rs: cmd = None while proc.commands stays populated)
    rt.proc.lock().unwrap().cmd = None;
    let info_acc1 = rt.info.lock().unwrap().clone();
    assert_eq!(hub.session_commands("s-cmd").unwrap()[0].name, "acc1-only-skill");
    assert!(hub.is_skill_invocation(&rt, &info_acc1, "/acc1-only-skill run"));

    // 2. Explicit account switch on stopped session invalidates stale proc.commands
    {
        let mut i = rt.info.lock().unwrap();
        i.account_id = Some(acc2.clone());
    }
    let info_acc2 = rt.info.lock().unwrap().clone();
    assert!(hub.session_commands("s-cmd").unwrap().is_empty(), "acc1 proc.commands must not leak after switching to acc2");
    assert!(!hub.is_skill_invocation(&rt, &info_acc2, "/acc1-only-skill run"));

    // 3. Worktree cwd switch invalidates stale proc.commands for the original cwd even on the same account
    {
        let mut i = rt.info.lock().unwrap();
        i.account_id = Some(acc1.clone());
        i.cwd = wt.to_string_lossy().into_owned();
    }
    let info_wt = rt.info.lock().unwrap().clone();
    assert!(hub.session_commands("s-cmd").unwrap().is_empty(), "main repo proc.commands must not leak after switching into worktree");
    assert!(!hub.is_skill_invocation(&rt, &info_wt, "/acc1-only-skill run"));

    // 4. Session following active account (account_id = None) invalidates when host active account changes
    let _rx2 = live(&hub, "s-active", SessionMode::Structured, SessionStatus::Idle, 100);
    let rt2 = hub.get("s-active").unwrap();
    {
        let mut i = rt2.info.lock().unwrap();
        i.tool = ToolKind::Claude;
        i.cwd = repo.to_string_lossy().into_owned();
        i.account_id = None;
    }
    rt2.proc.lock().unwrap().launched_account = Some(acc1.clone());
    Emitter { hub: hub.clone(), sid: "s-active".into(), gen: 0 }.commands(vec![SlashCommand {
        name: "active-acc1-skill".into(),
        description: "Active".into(),
        hint: String::new(),
        kind: Some("skill".into()),
        display_name: None,
        scope: Some("user".into()),
    }]);
    rt2.proc.lock().unwrap().cmd = None;
    accounts.activate(&AgentId::builtin("claude"), &acc2).unwrap();
    let info_active2 = rt2.info.lock().unwrap().clone();
    assert!(hub.session_commands("s-active").unwrap().is_empty(), "old active account commands must not leak when default account switches");
    assert!(!hub.is_skill_invocation(&rt2, &info_active2, "/active-acc1-skill run"));
}

#[tokio::test]
async fn command_flights_dedupes_concurrent_probes_and_allows_retry_on_error() {
    use std::sync::atomic::AtomicUsize;

    let flights = Arc::new(super::CommandFlights::default());
    let calls = Arc::new(AtomicUsize::new(0));
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let sample = SlashCommand {
        name: "lint".into(),
        description: "Lint".into(),
        hint: String::new(),
        kind: Some("skill".into()),
        display_name: None,
        scope: Some("repo".into()),
    };

    // 1. Concurrent callers share one in-flight execution
    let c1 = Arc::clone(&calls);
    let e1 = Arc::clone(&entered);
    let r1 = Arc::clone(&release);
    let f1 = Arc::clone(&flights);
    let s1 = sample.clone();
    let t1 = tokio::spawn(async move {
        f1.run("codex|/repo|acc1".into(), move || async move {
            c1.fetch_add(1, Ordering::SeqCst);
            e1.notify_one();
            r1.notified().await;
            Ok(vec![s1])
        })
        .await
    });

    entered.notified().await;

    let c2 = Arc::clone(&calls);
    let f2 = Arc::clone(&flights);
    let s2 = sample.clone();
    let t2 = tokio::spawn(async move {
        f2.run("codex|/repo|acc1".into(), move || async move {
            c2.fetch_add(1, Ordering::SeqCst);
            Ok(vec![s2])
        })
        .await
    });

    tokio::task::yield_now().await;
    release.notify_one();

    let (res1, res2) = tokio::join!(t1, t2);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(res1.unwrap().unwrap(), vec![sample.clone()]);
    assert_eq!(res2.unwrap().unwrap(), vec![sample.clone()]);
    assert!(flights.map.lock().unwrap().is_empty());

    // 2. Errors propagate without sticking and allow immediate retry
    let entered2 = Arc::new(tokio::sync::Notify::new());
    let release2 = Arc::new(tokio::sync::Notify::new());
    let c3 = Arc::clone(&calls);
    let e3 = Arc::clone(&entered2);
    let r3 = Arc::clone(&release2);
    let f3 = Arc::clone(&flights);
    let t3 = tokio::spawn(async move {
        f3.run("codex|/repo|acc1".into(), move || async move {
            c3.fetch_add(1, Ordering::SeqCst);
            e3.notify_one();
            r3.notified().await;
            bail!("probe failed")
        })
        .await
    });

    entered2.notified().await;

    let c4 = Arc::clone(&calls);
    let f4 = Arc::clone(&flights);
    let s4 = sample.clone();
    let t4 = tokio::spawn(async move {
        f4.run("codex|/repo|acc1".into(), move || async move {
            c4.fetch_add(1, Ordering::SeqCst);
            Ok(vec![s4])
        })
        .await
    });

    tokio::task::yield_now().await;
    release2.notify_one();

    let (res3, res4) = tokio::join!(t3, t4);
    assert!(res3.unwrap().unwrap_err().to_string().contains("probe failed"));
    assert!(res4.unwrap().unwrap_err().to_string().contains("probe failed"));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert!(flights.map.lock().unwrap().is_empty());

    let c5 = Arc::clone(&calls);
    let s5 = sample.clone();
    let recovered = flights
        .run("codex|/repo|acc1".into(), move || async move {
            c5.fetch_add(1, Ordering::SeqCst);
            Ok(vec![s5])
        })
        .await
        .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert_eq!(recovered, vec![sample.clone()]);
    assert!(flights.map.lock().unwrap().is_empty());

    // 3. Aborting the leader future leaves followers unaffected
    let entered3 = Arc::new(tokio::sync::Notify::new());
    let release3 = Arc::new(tokio::sync::Notify::new());
    let e5 = Arc::clone(&entered3);
    let r5 = Arc::clone(&release3);
    let f5 = Arc::clone(&flights);
    let s6 = sample.clone();
    let leader = tokio::spawn(async move {
        f5.run("codex|/repo|acc1".into(), move || async move {
            e5.notify_one();
            r5.notified().await;
            Ok(vec![s6])
        })
        .await
    });
    entered3.notified().await;

    let f6 = Arc::clone(&flights);
    let follower = f6.run("codex|/repo|acc1".into(), || async {
        panic!("follower must share leader flight");
    });
    tokio::pin!(follower);
    tokio::select! {
        biased;
        _ = &mut follower => panic!("follower resolved prematurely"),
        _ = std::future::ready(()) => {}
    }

    leader.abort();
    let _ = leader.await;
    release3.notify_one();
    assert_eq!(follower.await.unwrap(), vec![sample]);
    assert!(flights.map.lock().unwrap().is_empty());
}

#[tokio::test]
async fn yi_console_unified_gateway_domains_review_and_confirm_flow() {
    let dir = tempfile::tempdir().unwrap();
    let mut settings = DaemonSettings::default();
    settings.memory.enabled = true;
    let hub = Hub::new(crate::store::Store::open_memory().unwrap(), settings);
    let _rx_main = live(&hub, "main-1", SessionMode::Structured, SessionStatus::Idle, 1);
    {
        let rt = hub.get("main-1").unwrap();
        let mut i = rt.info.lock().unwrap();
        i.cwd = dir.path().to_string_lossy().to_string();
        hub.store.save_session(&i).unwrap();
    }
    let _rx_other = live(&hub, "other-1", SessionMode::Structured, SessionStatus::Running, 1);
    let _rx_bot = live(&hub, "bot-1", SessionMode::Structured, SessionStatus::Idle, 1);
    {
        let rt = hub.get("bot-1").unwrap();
        let mut i = rt.info.lock().unwrap();
        i.bot = Some(BotLink {
            bot_id: "b1".into(),
            bot_name: "Ops".into(),
            role: "bot".into(),
            task_id: None,
            client_id: "c1".into(),
        });
        hub.store.save_session(&i).unwrap();
    }
    let _rx_rev = live(&hub, "rev-1", SessionMode::Structured, SessionStatus::Idle, 1);
    {
        let rt = hub.get("rev-1").unwrap();
        let mut i = rt.info.lock().unwrap();
        i.parent_id = Some("main-1".into());
        i.side_chat = true;
        i.cwd = dir.path().to_string_lossy().to_string();
        i.review = Some(ReviewMeta {
            scope: "uncommitted".into(),
            uncommitted_filter: None,
            base: None,
            target: None,
            include_uncommitted: None,
            merge_base: None,
            base_rev: None,
            end_rev: None,
            commits: vec![],
            contiguous: None,
            range_expr: None,
            scope_label: Some("Uncommitted".into()),
            included_files: vec!["src/a.rs".into()],
            excluded_files: vec![],
            total_files_count: Some(1),
        });
        hub.store.save_session(&i).unwrap();
    }

    let cmcp = crate::console_mcp::ConsoleMcp::new(dir.path().join("tickets"));
    cmcp.ensure_session("main-1", dir.path(), false).unwrap();
    cmcp.ensure_session("bot-1", dir.path(), true).unwrap();
    cmcp.ensure_session("rev-1", dir.path(), false).unwrap();
    let read_ticket = |sid: &str| -> String {
        let v: Value = serde_json::from_slice(&std::fs::read(dir.path().join("tickets").join(format!("{sid}.json"))).unwrap()).unwrap();
        v["ticket"].as_str().unwrap().to_string()
    };
    let t_main = read_ticket("main-1");
    let t_bot = read_ticket("bot-1");
    let t_rev = read_ticket("rev-1");

    // 1. tools/list exposes yi_guide + yi_call + eligible promoted shortcuts (MAIN gets spawn/wait_subagent; bot/review stay 2-tool)
    let list = cmcp.mcp(&hub, "main-1", &t_main, json!({"method": "tools/list"})).await.unwrap();
    let names: Vec<&str> = list["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, vec!["yi_guide", "yi_call", "spawn_subagent", "wait_subagent"]);
    let bot_list = cmcp.mcp(&hub, "bot-1", &t_bot, json!({"method": "tools/list"})).await.unwrap();
    let bot_names: Vec<&str> = bot_list["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(bot_names, vec!["yi_guide", "yi_call"]);
    let rev_list = cmcp.mcp(&hub, "rev-1", &t_rev, json!({"method": "tools/list"})).await.unwrap();
    let rev_names: Vec<&str> = rev_list["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(rev_names, vec!["yi_guide", "yi_call"]);

    // 2. Bot session sees ONLY read-only memory domain
    let bot_guide = cmcp.mcp(&hub, "bot-1", &t_bot, json!({"method": "tools/call", "params": {"name": "yi_guide", "arguments": {}}})).await.unwrap();
    let bot_doms: Vec<&str> = bot_guide["structuredContent"]["domains"].as_array().unwrap().iter().map(|d| d["domain"].as_str().unwrap()).collect();
    assert_eq!(bot_doms, vec!["memory"]);
    let bot_mem_actions: Vec<&str> = bot_guide["structuredContent"]["domains"][0]["actions"].as_array().unwrap().iter().map(|a| a["name"].as_str().unwrap()).collect();
    assert!(!bot_mem_actions.contains(&"save"));
    let bot_denied = cmcp.mcp(&hub, "bot-1", &t_bot, json!({"method": "tools/call", "params": {"name": "yi_call", "arguments": {"action": "session.info"}}})).await.unwrap();
    assert_eq!(bot_denied["isError"], true);

    // 3. Review side chat submits structured findings; main session reads & resolves them
    let sub = cmcp.mcp(&hub, "rev-1", &t_rev, json!({
        "method": "tools/call",
        "params": {
            "name": "yi_call",
            "arguments": {
                "action": "review.submit_findings",
                "args": {
                    "prose": "One bug found.",
                    "findings": [{"severity": "high", "title": "Leak", "file": "src/a.rs", "line": 12, "summary": "Unclosed handle"}]
                }
            }
        }
    })).await.unwrap();
    assert_eq!(sub["isError"], false);
    assert_eq!(sub["structuredContent"]["count"], 1);

    let findings = cmcp.mcp(&hub, "main-1", &t_main, json!({
        "method": "tools/call",
        "params": {"name": "yi_call", "arguments": {"action": "review.findings", "args": {"reviewSessionId": "rev-1"}}}
    })).await.unwrap();
    assert_eq!(findings["isError"], false);
    assert_eq!(findings["structuredContent"]["counts"]["high"], 1);
    assert_eq!(findings["structuredContent"]["findings"][0]["id"], "ri-0");

    let resolved = cmcp.mcp(&hub, "main-1", &t_main, json!({
        "method": "tools/call",
        "params": {"name": "yi_call", "arguments": {"action": "review.resolve", "args": {"reviewSessionId": "rev-1", "findingId": "ri-0", "status": "adopted", "note": "Fixed"}}}
    })).await.unwrap();
    assert_eq!(resolved["isError"], false);
    let after = cmcp.mcp(&hub, "main-1", &t_main, json!({
        "method": "tools/call",
        "params": {"name": "yi_call", "arguments": {"action": "review.findings", "args": {"reviewSessionId": "rev-1"}}}
    })).await.unwrap();
    assert_eq!(after["structuredContent"]["counts"]["adopted"], 1);
    assert_eq!(after["structuredContent"]["findings"][0]["status"], "adopted");

    // 4. L2 Confirm action queues confirmation card when not autonomous, then executes on approve
    let confirm_res = cmcp.mcp(&hub, "main-1", &t_main, json!({
        "method": "tools/call",
        "params": {"name": "yi_call", "arguments": {"action": "session.interrupt", "args": {"sessionId": "other-1"}}}
    })).await.unwrap();
    assert_eq!(confirm_res["isError"], false);
    assert_eq!(confirm_res["structuredContent"]["status"], "pending_confirmation");
    let cid = confirm_res["structuredContent"]["confirmId"].as_str().unwrap().to_string();
    assert_eq!(cmcp.list_pending_confirms(Some("main-1")).len(), 1);

    let rej = cmcp.resolve_confirm(&hub, &cid, false).await.unwrap();
    assert_eq!(rej["status"], "rejected");
    assert!(cmcp.list_pending_confirms(Some("main-1")).is_empty());

    // Re-queue and approve
    let confirm_res2 = cmcp.mcp(&hub, "main-1", &t_main, json!({
        "method": "tools/call",
        "params": {"name": "yi_call", "arguments": {"action": "session.interrupt", "args": {"sessionId": "other-1"}}}
    })).await.unwrap();
    let cid2 = confirm_res2["structuredContent"]["confirmId"].as_str().unwrap().to_string();
    let ok = cmcp.resolve_confirm(&hub, &cid2, true).await.unwrap();
    assert_eq!(ok["status"], "approved");
    assert!(ok["resultSummary"].as_str().is_some_and(|s| !s.is_empty()));
}

fn init_test_git_repo(dir: &Path) {
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .current_dir(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["init"]);
    git(&["config", "user.email", "test@example.com"]);
    git(&["config", "user.name", "Test"]);
    std::fs::write(dir.join("README.md"), "hello\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-m", "init"]);
}

#[tokio::test]
async fn console_mcp_worktree_enter_defers_while_running_and_prefixes_slug() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    let wt_root = dir.path().join("wts");
    std::fs::create_dir_all(&repo).unwrap();
    init_test_git_repo(&repo);

    let mut settings = DaemonSettings::default();
    settings.worktree_root = Some(wt_root.to_string_lossy().to_string());
    let hub = Hub::new(crate::store::Store::open_memory().unwrap(), settings);
    // Use realistic generation >= 1 so retiring the process increments gen and exercises post-migration queue drain
    let mut rx = live(&hub, "s-wt", SessionMode::Structured, SessionStatus::Running, 1);
    {
        let rt = hub.get("s-wt").unwrap();
        rt.proc.lock().unwrap().generation = 1;
        let mut i = rt.info.lock().unwrap();
        i.cwd = repo.to_string_lossy().to_string();
        hub.store.save_session(&i).unwrap();
    }
    let cmcp = crate::console_mcp::ConsoleMcp::new(dir.path().join("tickets"));
    cmcp.ensure_session("s-wt", &repo, false).unwrap();
    let ticket: Value = serde_json::from_slice(
        &std::fs::read(dir.path().join("tickets").join("s-wt.json")).unwrap(),
    )
    .unwrap();
    let tok = ticket["ticket"].as_str().unwrap().to_string();

    // Calling worktree.enter during an active Running turn must schedule instead of failing,
    // and preserve semantic branch names directly without prepending any global prefix.
    let res = cmcp
        .mcp(
            &hub,
            "s-wt",
            &tok,
            json!({
                "method": "tools/call",
                "params": {
                    "name": "yi_call",
                    "arguments": {
                        "action": "worktree.enter",
                        "args": {"branchSlug": "refactor/isolate-module"}
                    }
                }
            }),
        )
        .await
        .unwrap();
    assert_eq!(res["isError"], false, "{res}");
    assert_eq!(res["structuredContent"]["scheduled"], true);
    assert_eq!(res["structuredContent"]["deferredUntilTurnEnd"], true);
    assert_eq!(res["structuredContent"]["branch"], "refactor/isolate-module");
    assert!(hub.info("s-wt").unwrap().worktree.is_none());

    // Queue a message while pending_enter_worktree is active: must queue instead of steering into old process
    hub.send("s-wt", "follow-up in new worktree", vec![], true, None).unwrap();
    assert!(rx.try_recv().is_err(), "queued message must not steer into old process before worktree migration");
    assert_eq!(hub.info("s-wt").unwrap().queued.len(), 1);

    // While a background task is still running, TurnEnd must hold BOTH migration and queued message dispatch
    let em = Emitter { hub: hub.clone(), sid: "s-wt".into(), gen: 1 };
    em.background_tasks(vec![BackgroundTask {
        id: "bg-1".into(),
        kind: "local_bash".into(),
        description: "wait".into(),
        started_at: 1,
        output_file: None,
        unstoppable: true,
        ..Default::default()
    }]);
    em.event(EventBody::TurnEnd { stop_reason: Some("end_turn".into()), model: None });
    assert!(hub.info("s-wt").unwrap().worktree.is_none(), "tasks_left must hold migration");
    assert_eq!(hub.info("s-wt").unwrap().queued.len(), 1, "tasks_left with pending worktree must NOT dispatch queue to old main repo");
    assert!(rx.try_recv().is_err(), "old adapter must not receive queued prompt before migration");

    // Simulate the real adapter loop exiting upon AdapterCmd::Kill so retire_idle_process finishes promptly,
    // and fail spec_for deterministically so we can observe post-migration queue dispatch running after gen bump.
    let adapter_task = tokio::spawn(async move {
        while let Some(cmd) = rx.recv().await {
            if matches!(cmd, AdapterCmd::Kill) {
                break;
            }
        }
    });
    hub.fail_next_spec_for.store(true, Ordering::Release);
    em.background_tasks(vec![]);

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let info = hub.info("s-wt").unwrap();
        if info.worktree.is_some() && info.queue_paused.as_deref() == Some("error") {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for deferred worktree migration + post-migration queue drain: {info:?}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    adapter_task.await.unwrap();

    let after = hub.info("s-wt").unwrap();
    let wt = after.worktree.expect("session should have migrated into worktree once settled");
    assert_eq!(wt.branch, "refactor/isolate-module");
    assert_ne!(after.cwd, repo.to_string_lossy().to_string());
    assert!(
        hub.get("s-wt").unwrap().proc.lock().unwrap().generation > 1,
        "process generation should have incremented on retire"
    );
}

#[tokio::test]
async fn console_mcp_review_mixed_multi_round_and_crashed_queued_wait() {
    let dir = tempfile::tempdir().unwrap();
    let hub = Hub::new(crate::store::Store::open_memory().unwrap(), DaemonSettings::default());
    let _r_main = live(&hub, "main-mix", SessionMode::Structured, SessionStatus::Idle, 1);
    let _r_rev = live(&hub, "rev-mix", SessionMode::Structured, SessionStatus::Running, 1);
    {
        let rt = hub.get("rev-mix").unwrap();
        let mut i = rt.info.lock().unwrap();
        i.parent_id = Some("main-mix".into());
        i.side_chat = true;
        i.cwd = dir.path().to_string_lossy().to_string();
        i.review = Some(ReviewMeta {
            scope: "uncommitted".into(),
            uncommitted_filter: None,
            base: None,
            target: None,
            include_uncommitted: None,
            merge_base: None,
            base_rev: None,
            end_rev: None,
            commits: vec![],
            contiguous: None,
            range_expr: None,
            scope_label: Some("Uncommitted".into()),
            included_files: vec!["src/a.rs".into()],
            excluded_files: vec![],
            total_files_count: Some(1),
        });
        hub.store.save_session(&i).unwrap();
    }
    let em = Emitter { hub: hub.clone(), sid: "rev-mix".into(), gen: 0 };

    // Round 1: ONLY submit_findings -> round 1, id ri-0
    em.event(EventBody::UserMessage { text: "round 1".into(), images: vec![], origin: None });
    let s1 = crate::review_service::submit_findings(
        &hub,
        "rev-mix",
        "r1",
        &[json!({"severity": "high", "title": "R1 bug", "file": "src/a.rs", "line": 1, "summary": "r1"})],
    )
    .unwrap();
    assert_eq!(s1["round"], 1);
    assert_eq!(s1["findings"][0]["id"], "ri-0");

    // Round 2: ONLY yi-review-json -> round 2, id ri1-0 (sleep > 15.6ms Windows system clock tick)
    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    em.event(EventBody::UserMessage { text: "round 2".into(), images: vec![], origin: None });
    em.event(EventBody::AssistantText {
        id: "m2".into(),
        text: "r2\n```yi-review-json\n[{\"severity\":\"medium\",\"title\":\"R2 bug\",\"file\":\"src/a.rs\",\"line\":2,\"summary\":\"r2\"}]\n```".into(),
    });
    let snap2 = crate::review_service::get_review_snapshot(&hub, "rev-mix").unwrap();
    assert_eq!(snap2.round, 2);
    assert_eq!(snap2.findings[0].id, "ri1-0");

    // Round 3: ONLY yi-review-json again -> must advance to round 3 / ri2-0 (NOT collide with round 2 / ri1-0)
    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    em.event(EventBody::UserMessage { text: "round 3".into(), images: vec![], origin: None });
    em.event(EventBody::AssistantText {
        id: "m3".into(),
        text: "r3\n```yi-review-json\n[{\"severity\":\"low\",\"title\":\"R3 bug\",\"file\":\"src/a.rs\",\"line\":3,\"summary\":\"r3\"}]\n```".into(),
    });
    let snap3 = crate::review_service::get_review_snapshot(&hub, "rev-mix").unwrap();
    assert_eq!(snap3.round, 3);
    assert_eq!(snap3.findings[0].id, "ri2-0");

    // Round 4: submit_findings after two parsed-only rounds -> must advance to round 4 / ri3-0
    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    em.event(EventBody::UserMessage { text: "round 4".into(), images: vec![], origin: None });
    let s4 = crate::review_service::submit_findings(
        &hub,
        "rev-mix",
        "r4",
        &[json!({"severity": "high", "title": "R4 bug", "file": "src/a.rs", "line": 4, "summary": "r4"})],
    )
    .unwrap();
    assert_eq!(s4["round"], 4);
    assert_eq!(s4["findings"][0]["id"], "ri3-0");

    // ri1-5: Crashed session with queued message still in rt.queue must settle immediately instead of timing out
    let before_seq = hub.info("rev-mix").unwrap().last_seq;
    // Queue onto a running ACP-like (Cursor) or non-steering session, or push directly to queue while Running then exit
    {
        let rt = hub.get("rev-mix").unwrap();
        rt.queue.lock().unwrap().push_back(Queued {
            id: "q1".into(),
            text: "queued follow-up".into(),
            images: vec![],
            now: false,
            origin: None,
            reads: vec![],
            human_takeover: false,
            schedule_id: None,
        });
        hub.sync_queue(&rt);
    }
    em.status(SessionStatus::Exited, None);
    assert_eq!(hub.info("rev-mix").unwrap().queued.len(), 1);
    let t0 = std::time::Instant::now();
    assert!(
        crate::review_service::wait_until_settled(&hub, "rev-mix", before_seq, 10).await,
        "crashed/exited session with un-drained queue must settle immediately"
    );
    assert!(t0.elapsed() < std::time::Duration::from_secs(1));
}

#[tokio::test]
async fn console_mcp_session_create_auto_perm_rank_and_tool_validation() {
    let dir = tempfile::tempdir().unwrap();
    let hub = Hub::new(crate::store::Store::open_memory().unwrap(), DaemonSettings::default());
    let _r_auto = live(&hub, "m-auto", SessionMode::Structured, SessionStatus::Idle, 1);
    {
        let rt = hub.get("m-auto").unwrap();
        let mut i = rt.info.lock().unwrap();
        i.cwd = dir.path().to_string_lossy().to_string();
        i.permission_mode = Some("auto".into());
        hub.store.save_session(&i).unwrap();
    }
    let _r_def = live(&hub, "m-def", SessionMode::Structured, SessionStatus::Idle, 1);
    {
        let rt = hub.get("m-def").unwrap();
        let mut i = rt.info.lock().unwrap();
        i.cwd = dir.path().to_string_lossy().to_string();
        i.permission_mode = Some("default".into());
        hub.store.save_session(&i).unwrap();
    }
    let cmcp = crate::console_mcp::ConsoleMcp::new(dir.path().join("tickets"));
    cmcp.ensure_session("m-auto", dir.path(), false).unwrap();
    cmcp.ensure_session("m-def", dir.path(), false).unwrap();
    let tok_of = |sid: &str| -> String {
        let v: Value = serde_json::from_slice(
            &std::fs::read(dir.path().join("tickets").join(format!("{sid}.json"))).unwrap(),
        )
        .unwrap();
        v["ticket"].as_str().unwrap().to_string()
    };
    let t_auto = tok_of("m-auto");
    let t_def = tok_of("m-def");

    // Caller in `auto` CAN create Claude with `auto` and Cursor with `acceptEdits`
    let ok_claude_auto = cmcp
        .mcp(
            &hub,
            "m-auto",
            &t_auto,
            json!({"method": "tools/call", "params": {"name": "yi_call", "arguments": {"action": "session.create", "args": {"tool": "claude", "cwd": dir.path().to_string_lossy(), "permissionMode": "auto"}}}}),
        )
        .await
        .unwrap();
    assert_eq!(ok_claude_auto["isError"], false, "{ok_claude_auto}");

    let ok_cursor_accept = cmcp
        .mcp(
            &hub,
            "m-auto",
            &t_auto,
            json!({"method": "tools/call", "params": {"name": "yi_call", "arguments": {"action": "session.create", "args": {"tool": "cursor", "cwd": dir.path().to_string_lossy(), "permissionMode": "acceptEdits"}}}}),
        )
        .await
        .unwrap();
    assert_eq!(ok_cursor_accept["isError"], false, "{ok_cursor_accept}");

    // Explicitly requesting `auto` for Cursor (which does not support `auto`) must be rejected
    let bad_cursor_auto = cmcp
        .mcp(
            &hub,
            "m-auto",
            &t_auto,
            json!({"method": "tools/call", "params": {"name": "yi_call", "arguments": {"action": "session.create", "args": {"tool": "cursor", "cwd": dir.path().to_string_lossy(), "permissionMode": "auto"}}}}),
        )
        .await
        .unwrap();
    assert_eq!(bad_cursor_auto["isError"], true, "{bad_cursor_auto}");
    assert!(bad_cursor_auto["content"][0]["text"].as_str().unwrap().contains("does not support"));

    // Caller in `default` CANNOT escalate to `auto`
    let esc_auto = cmcp
        .mcp(
            &hub,
            "m-def",
            &t_def,
            json!({"method": "tools/call", "params": {"name": "yi_call", "arguments": {"action": "session.create", "args": {"tool": "claude", "cwd": dir.path().to_string_lossy(), "permissionMode": "auto"}}}}),
        )
        .await
        .unwrap();
    assert_eq!(esc_auto["isError"], true, "{esc_auto}");

    // Omitting `permissionMode` when `auto` caller creates a Cursor session must fall back to `default` (not pass unsupported `auto`)
    let auto_caller = crate::capabilities::CallerContext::from_session(
        hub.info("m-auto").unwrap(),
        dir.path().to_path_buf(),
        false,
        "test".into(),
    );
    let resolved_cursor = crate::console_mcp::domains::session::resolve_create_permission_mode(
        &hub,
        &auto_caller,
        &AgentId::try_new("cursor").unwrap(),
        &json!({"tool": "cursor", "cwd": dir.path().to_string_lossy()}),
    )
    .unwrap();
    assert_eq!(resolved_cursor, "default");
    let resolved_codex = crate::console_mcp::domains::session::resolve_create_permission_mode(
        &hub,
        &auto_caller,
        &AgentId::try_new("codex").unwrap(),
        &json!({"tool": "codex", "cwd": dir.path().to_string_lossy()}),
    )
    .unwrap();
    assert_eq!(resolved_codex, "auto");
    let ok_cursor_inherit = cmcp
        .mcp(
            &hub,
            "m-auto",
            &t_auto,
            json!({"method": "tools/call", "params": {"name": "yi_call", "arguments": {"action": "session.create", "args": {"tool": "cursor", "cwd": dir.path().to_string_lossy()}}}}),
        )
        .await
        .unwrap();
    assert_eq!(ok_cursor_inherit["isError"], false, "{ok_cursor_inherit}");
}

#[tokio::test]
async fn console_mcp_worktree_remove_canonical_guard_and_prune_skips_open_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    let wt_root = dir.path().join("wts");
    std::fs::create_dir_all(&repo).unwrap();
    init_test_git_repo(&repo);

    let (wt_free, _) = crate::gitops::worktree_add_session(
        &wt_root,
        &repo.to_string_lossy(),
        "free-wt",
        Some("feat/free-wt"),
        None,
        None,
        false,
    )
    .unwrap();
    let (wt_bound, _) = crate::gitops::worktree_add_session(
        &wt_root,
        &repo.to_string_lossy(),
        "bound-wt",
        Some("feat/bound-wt"),
        None,
        None,
        false,
    )
    .unwrap();

    let mut settings = DaemonSettings::default();
    settings.worktree_root = Some(wt_root.to_string_lossy().to_string());
    settings.console_mcp.autonomous_domains = vec!["worktree".into()];
    let hub = Hub::new(crate::store::Store::open_memory().unwrap(), settings);
    let _r1 = live(&hub, "s-main", SessionMode::Structured, SessionStatus::Idle, 0);
    {
        let rt = hub.get("s-main").unwrap();
        let mut i = rt.info.lock().unwrap();
        i.cwd = repo.to_string_lossy().to_string();
        hub.store.save_session(&i).unwrap();
    }
    let _r2 = live(&hub, "s-bound", SessionMode::Structured, SessionStatus::Idle, 0);
    {
        let rt = hub.get("s-bound").unwrap();
        let mut i = rt.info.lock().unwrap();
        i.cwd = wt_bound.clone();
        hub.store.save_session(&i).unwrap();
    }

    let cmcp = crate::console_mcp::ConsoleMcp::new(dir.path().join("tickets"));
    cmcp.ensure_session("s-main", &repo, false).unwrap();
    let ticket: Value = serde_json::from_slice(
        &std::fs::read(dir.path().join("tickets").join("s-main.json")).unwrap(),
    )
    .unwrap();
    let tok = ticket["ticket"].as_str().unwrap().to_string();

    // Non-canonical trailing-slash variant must still be blocked by active session binding guard
    let variant_bound = format!("{}/", wt_bound.replace('\\', "/"));
    let rm_res = cmcp
        .mcp(
            &hub,
            "s-main",
            &tok,
            json!({
                "method": "tools/call",
                "params": {
                    "name": "yi_call",
                    "arguments": {"action": "worktree.remove", "args": {"path": variant_bound}}
                }
            }),
        )
        .await
        .unwrap();
    assert_eq!(rm_res["isError"], true, "bound worktree variant must not be removable: {rm_res}");

    // Prune must remove the unbound clean merged worktree and skip the one bound to `s-bound`
    let prune_res = cmcp
        .mcp(
            &hub,
            "s-main",
            &tok,
            json!({
                "method": "tools/call",
                "params": {
                    "name": "yi_call",
                    "arguments": {"action": "worktree.prune", "args": {}}
                }
            }),
        )
        .await
        .unwrap();
    assert_eq!(prune_res["isError"], false, "{prune_res}");
    assert!(!Path::new(&wt_free).exists(), "unbound merged worktree should be pruned");
    assert!(Path::new(&wt_bound).exists(), "open-session-bound worktree must NEVER be pruned");
}

#[tokio::test]
async fn console_mcp_wait_until_settled_and_tail_reply_and_review_merge() {
    let dir = tempfile::tempdir().unwrap();
    let hub = Hub::new(crate::store::Store::open_memory().unwrap(), DaemonSettings::default());
    let _r_main = live(&hub, "main-r", SessionMode::Structured, SessionStatus::Idle, 0);
    let _r_rev = live(&hub, "rev-r", SessionMode::Structured, SessionStatus::Starting, 0);
    {
        let rt = hub.get("rev-r").unwrap();
        let mut i = rt.info.lock().unwrap();
        i.parent_id = Some("main-r".into());
        i.side_chat = true;
        i.cwd = dir.path().to_string_lossy().to_string();
        i.review = Some(ReviewMeta {
            scope: "uncommitted".into(),
            uncommitted_filter: None,
            base: None,
            target: None,
            include_uncommitted: None,
            merge_base: None,
            base_rev: None,
            end_rev: None,
            commits: vec![],
            contiguous: None,
            range_expr: None,
            scope_label: Some("Uncommitted".into()),
            included_files: vec!["src/x.rs".into()],
            excluded_files: vec![],
            total_files_count: Some(1),
        });
        hub.store.save_session(&i).unwrap();
    }
    let em = Emitter { hub: hub.clone(), sid: "rev-r".into(), gen: 0 };

    // 1. Premature startup Idle after UserMessage without TurnEnd must NOT settle wait_until_settled
    em.event(EventBody::UserMessage { text: "review round 1".into(), images: vec![], origin: None });
    em.status(SessionStatus::Idle, None);
    let hub_w = hub.clone();
    let handle = tokio::spawn(async move {
        crate::review_service::wait_until_settled(&hub_w, "rev-r", 0, 5).await
    });
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    assert!(!handle.is_finished(), "startup Idle before TurnEnd must not settle wait_until_settled");

    // Emit >200 tool events + final AssistantText + TurnEnd (tests both ri-2 and ri-11)
    for idx in 0..210 {
        em.event(EventBody::ToolCall {
            id: format!("tc-{idx}"),
            name: "read".into(),
            title: "read".into(),
            input: json!({}),
            diffs: vec![],
        });
    }
    let round1_json = "Summary r1\n\n```yi-review-json\n[\n  {\"severity\":\"high\",\"title\":\"Old bug 1\",\"file\":\"src/x.rs\",\"line\":10,\"summary\":\"s1\"},\n  {\"severity\":\"low\",\"title\":\"Old bug 2\",\"file\":\"src/x.rs\",\"line\":20,\"summary\":\"s2\"}\n]\n```";
    em.event(EventBody::AssistantText { id: "a1".into(), text: round1_json.into() });
    em.event(EventBody::TurnEnd { stop_reason: Some("end_turn".into()), model: None });

    assert!(handle.await.unwrap(), "wait_until_settled should succeed after TurnEnd");
    let latest = crate::console_mcp::domains::latest_assistant_reply_after(&hub, "rev-r", 0).unwrap();
    assert!(latest.contains("Old bug 2"), "tail lookup must survive >200 tool events");

    // 2. Round 2: new review UserMessage, then submit_findings (0 issues, clean re-review!) followed by same-turn yi-review-json
    let snap1 = crate::review_service::get_review_snapshot(&hub, "rev-r").unwrap();
    assert_eq!(snap1.round, 1);
    assert_eq!(snap1.findings.len(), 2);

    // Ensure timestamp advances strictly past Round 1
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    em.event(EventBody::UserMessage { text: "please re-review".into(), images: vec![], origin: None });
    let sub2 = crate::review_service::submit_findings(&hub, "rev-r", "All clean now.", &[]).unwrap();
    assert_eq!(sub2["round"], 2, "submit_findings must share unified round counter with parsed yi-review-json");
    // Same-turn trailing yi-review-json arriving AFTER submit_findings must NOT override submit_findings
    let stale_prose = "Prose\n```yi-review-json\n[{\"severity\":\"low\",\"title\":\"Noise\",\"file\":\"src/x.rs\",\"line\":1,\"summary\":\"n\"}]\n```";
    em.event(EventBody::AssistantText { id: "a2".into(), text: stale_prose.into() });
    let snap2 = crate::review_service::get_review_snapshot(&hub, "rev-r").unwrap();
    assert_eq!(snap2.round, 2);
    assert_eq!(snap2.source, "submitted");
    assert!(snap2.findings.is_empty(), "same-turn submit_findings must remain authoritative over trailing yi-review-json");

    // Round 3: submit_findings with 1 finding gets ri2-0 (never colliding with ri-0)
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    em.event(EventBody::UserMessage { text: "third pass".into(), images: vec![], origin: None });
    let sub3 = crate::review_service::submit_findings(
        &hub,
        "rev-r",
        "One new item",
        &[json!({"severity": "medium", "title": "New", "file": "src/x.rs", "line": 30, "summary": "new"})],
    )
    .unwrap();
    assert_eq!(sub3["round"], 3);
    assert_eq!(sub3["findings"][0]["id"], "ri2-0");

    // 3. Deleted session returns false immediately from wait_until_settled
    let t0 = std::time::Instant::now();
    assert!(!crate::review_service::wait_until_settled(&hub, "nonexistent-session", 0, 10).await);
    assert!(t0.elapsed() < std::time::Duration::from_secs(1));
}

#[tokio::test]
async fn console_mcp_session_search_guards_and_confirm_persistence() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    init_test_git_repo(&repo);
    let repo_str = repo.to_string_lossy().to_string();
    let base_ref = "refs/yi/checkpoints/m1/t1-base".to_string();
    let end_ref = "refs/yi/checkpoints/m1/t1-end".to_string();
    assert!(crate::gitops::capture_checkpoint(&repo_str, &base_ref).unwrap().is_some());
    std::fs::write(repo.join("README.md"), "hello\ncheckpoint diff line\n").unwrap();
    assert!(crate::gitops::capture_checkpoint(&repo_str, &end_ref).unwrap().is_some());

    let db_path = dir.path().join("state.db");
    let mut settings = DaemonSettings::default();
    settings.memory.enabled = true;
    settings.memory.write_policy = "confirm".into();
    let hub = Hub::new(crate::store::Store::open(&db_path).unwrap(), settings);

    let _r_main = live(&hub, "m1", SessionMode::Structured, SessionStatus::Idle, 0);
    {
        let rt = hub.get("m1").unwrap();
        let mut i = rt.info.lock().unwrap();
        i.cwd = repo_str.clone();
        i.permission_mode = Some("default".into());
        i.checkpoints = vec![TurnCheckpoint {
            turn: 1,
            user_seq: 1,
            turn_end_seq: Some(2),
            base_ref,
            end_ref: Some(end_ref),
            files_changed: 1,
            added: 1,
            deleted: 0,
            paths: vec![],
        }];
        hub.store.save_session(&i).unwrap();
    }
    let _r_side = live(&hub, "side-1", SessionMode::Structured, SessionStatus::Idle, 0);
    {
        let rt = hub.get("side-1").unwrap();
        let mut i = rt.info.lock().unwrap();
        i.parent_id = Some("m1".into());
        i.side_chat = true;
        i.cwd = repo.to_string_lossy().to_string();
        hub.store.save_session(&i).unwrap();
    }
    let _r_bot = live(&hub, "bot-x", SessionMode::Structured, SessionStatus::Running, 0);
    {
        let rt = hub.get("bot-x").unwrap();
        let mut i = rt.info.lock().unwrap();
        i.bot = Some(BotLink {
            bot_id: "bx".into(),
            bot_name: "BotX".into(),
            role: "bot".into(),
            task_id: None,
            client_id: "c".into(),
        });
        hub.store.save_session(&i).unwrap();
    }
    let _r_top = live(&hub, "top-2", SessionMode::Structured, SessionStatus::Running, 0);

    // Emit keyword in side chat AND in 30 unrelated sessions (ri-9 crowding + side-chat inclusion)
    let em_side = Emitter { hub: hub.clone(), sid: "side-1".into(), gen: 0 };
    em_side.event(EventBody::AssistantText { id: "s1".into(), text: "found alpha_needle_99 in side chat".into() });
    for idx in 0..30 {
        let uid = format!("unrel-{idx}");
        let _ru = live(&hub, &uid, SessionMode::Structured, SessionStatus::Idle, 0);
        let em_u = Emitter { hub: hub.clone(), sid: uid, gen: 0 };
        em_u.event(EventBody::AssistantText { id: format!("u-{idx}"), text: "alpha_needle_99 noise".into() });
    }

    let cmcp = crate::console_mcp::ConsoleMcp::new(dir.path().join("tickets"));
    cmcp.ensure_session("m1", &repo, false).unwrap();
    let tok = {
        let p = dir.path().join("tickets").join("m1.json");
        let v: Value = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
        v["ticket"].as_str().unwrap().to_string()
    };

    // ri-7: session.checkpoint_diff omits raw `diff` from structuredContent.files while keeping text diff
    let cp_res = cmcp
        .mcp(
            &hub,
            "m1",
            &tok,
            json!({"method": "tools/call", "params": {"name": "yi_call", "arguments": {"action": "session.checkpoint_diff", "args": {"turn": 1}}}}),
        )
        .await
        .unwrap();
    assert_eq!(cp_res["isError"], false, "{cp_res}");
    assert!(cp_res["content"][0]["text"].as_str().unwrap().contains("checkpoint diff line"));
    assert!(
        cp_res["structuredContent"]["files"][0].get("diff").is_none(),
        "structuredContent.files must omit raw diff: {}",
        cp_res["structuredContent"]
    );

    // ri-9: session.search finds side-1 despite 30 newer unrelated sessions
    let sres = cmcp
        .mcp(
            &hub,
            "m1",
            &tok,
            json!({"method": "tools/call", "params": {"name": "yi_call", "arguments": {"action": "session.search", "args": {"query": "alpha_needle_99", "limit": 5}}}}),
        )
        .await
        .unwrap();
    assert_eq!(sres["isError"], false, "{sres}");
    let hits = sres["structuredContent"]["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["sessionId"], "side-1");

    // ri-3: memory.undo blocked when host write_policy == "confirm"
    let undo_res = cmcp
        .mcp(
            &hub,
            "m1",
            &tok,
            json!({"method": "tools/call", "params": {"name": "yi_call", "arguments": {"action": "memory.undo", "args": {"undoId": "u-123"}}}}),
        )
        .await
        .unwrap();
    assert_eq!(undo_res["isError"], true);
    assert!(undo_res["content"][0]["text"].as_str().unwrap().contains("confirm"));

    // ri-10: session.create blocks privilege escalation (default -> bypass)
    let esc_res = cmcp
        .mcp(
            &hub,
            "m1",
            &tok,
            json!({"method": "tools/call", "params": {"name": "yi_call", "arguments": {"action": "session.create", "args": {"tool": "claude", "cwd": "/tmp", "permissionMode": "bypass"}}}}),
        )
        .await
        .unwrap();
    assert_eq!(esc_res["isError"], true);

    // ri-10: autonomous session domain blocks silent bypass creation even for a bypass caller
    {
        let rt = hub.get("m1").unwrap();
        rt.info.lock().unwrap().permission_mode = Some("bypass".into());
        hub.settings.write().unwrap().console_mcp.autonomous_domains = vec!["session".into()];
    }
    let auto_bypass = cmcp
        .mcp(
            &hub,
            "m1",
            &tok,
            json!({"method": "tools/call", "params": {"name": "yi_call", "arguments": {"action": "session.create", "args": {"tool": "claude", "cwd": "/tmp", "permissionMode": "bypass"}}}}),
        )
        .await
        .unwrap();
    assert_eq!(auto_bypass["isError"], true);
    hub.settings.write().unwrap().console_mcp.autonomous_domains.clear();

    // ri-10: summarize_confirm("create") displays permissionMode, worktree, and prompt preview
    let sum = crate::console_mcp::domains::summarize_confirm(
        "session",
        "create",
        &json!({"tool": "claude", "cwd": "/repo", "permissionMode": "default", "worktree": true, "prompt": "Inspect auth.rs"}),
    )
    .unwrap();
    assert!(sum.contains("perm=default"), "{sum}");
    assert!(sum.contains("worktree"), "{sum}");
    assert!(sum.contains("Inspect auth.rs"), "{sum}");

    // ri-10: session.interrupt blocks Bot sessions; session.send blocks side chats
    let int_bot = cmcp
        .mcp(
            &hub,
            "m1",
            &tok,
            json!({"method": "tools/call", "params": {"name": "yi_call", "arguments": {"action": "session.interrupt", "args": {"sessionId": "bot-x"}}}}),
        )
        .await
        .unwrap();
    assert_eq!(int_bot["isError"], true);
    let send_side = cmcp
        .mcp(
            &hub,
            "m1",
            &tok,
            json!({"method": "tools/call", "params": {"name": "yi_call", "arguments": {"action": "session.send", "args": {"sessionId": "side-1", "text": "hi"}}}}),
        )
        .await
        .unwrap();
    assert_eq!(send_side["isError"], true);

    // ri-8: L2 pending confirm survives simulated daemon restart via SQLite and returns resultSummary
    let cfm = cmcp
        .mcp(
            &hub,
            "m1",
            &tok,
            json!({"method": "tools/call", "params": {"name": "yi_call", "arguments": {"action": "session.interrupt", "args": {"sessionId": "top-2"}}}}),
        )
        .await
        .unwrap();
    assert_eq!(cfm["isError"], false);
    let cid = cfm["structuredContent"]["confirmId"].as_str().unwrap().to_string();
    drop(hub);

    let hub2 = Hub::new(crate::store::Store::open(&db_path).unwrap(), DaemonSettings::default());
    let restored = hub2.console_mcp.list_pending_confirms(Some("m1"));
    assert_eq!(restored.len(), 1, "pending confirm must survive daemon restart");
    assert_eq!(restored[0].confirm_id, cid);
    let rej = hub2.console_mcp.resolve_confirm(&hub2, &cid, false).await.unwrap();
    assert_eq!(rej["status"], "rejected");
    assert_eq!(rej["resultSummary"], "Rejected by user");
    assert!(hub2.store.load_console_pending_confirms().unwrap().is_empty());
}

#[tokio::test]
async fn console_mcp_split_session_and_worktree_rename_with_custom_prompts_and_non_git_auto_naming() {
    let dir = tempfile::tempdir().unwrap();
    let non_git = dir.path().join("plain-folder");
    let repo = dir.path().join("repo");
    let wt_root = dir.path().join("wts");
    std::fs::create_dir_all(&non_git).unwrap();
    std::fs::create_dir_all(&repo).unwrap();
    init_test_git_repo(&repo);

    let settings = DaemonSettings {
        worktree_root: Some(wt_root.to_string_lossy().to_string()),
        session_auto_rename: Some(true),
        allow_ai_session_rename: Some(true),
        allow_ai_worktree_rename: Some(true),
        session_naming_prompt: Some("Use short Chinese title with <= 12 chars".into()),
        worktree_naming_prompt: Some("Always use feat/<slug> or fix/<slug> with team rules".into()),
        ..Default::default()
    };
    let hub = Hub::new(crate::store::Store::open_memory().unwrap(), settings);
    let cmcp = crate::console_mcp::ConsoleMcp::new(dir.path().join("tickets"));
    let ticket_of = |sid: &str, cwd: &Path| {
        cmcp.ensure_session(sid, cwd, false).unwrap();
        let v: Value = serde_json::from_slice(&std::fs::read(dir.path().join("tickets").join(format!("{sid}.json"))).unwrap()).unwrap();
        v["ticket"].as_str().unwrap().to_string()
    };

    // 1) Non-Git session gets first-turn session.rename hint with custom session prompt,
    //    hides worktree.rename in yi_guide, and preserves manual titles when onlyIfAuto is true.
    let sid_ng = "s-non-git";
    let mut rx_ng = live(&hub, sid_ng, SessionMode::Structured, SessionStatus::Idle, 1);
    hub.get(sid_ng).unwrap().info.lock().unwrap().cwd = non_git.to_string_lossy().to_string();
    let tok_ng = ticket_of(sid_ng, &non_git);

    let guide_wt_ng = cmcp
        .mcp(&hub, sid_ng, &tok_ng, json!({"method": "tools/call", "params": {"name": "yi_guide", "arguments": {"domain": "worktree"}}}))
        .await
        .unwrap();
    let wt_actions_ng: Vec<&str> = guide_wt_ng["structuredContent"]["actions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|a| a["name"].as_str())
        .collect();
    assert!(!wt_actions_ng.contains(&"worktree.rename"), "non-Git session must not expose worktree.rename: {wt_actions_ng:?}");

    let blocked_wt_ng = cmcp
        .mcp(&hub, sid_ng, &tok_ng, json!({
            "method": "tools/call",
            "params": {"name": "yi_call", "arguments": {"action": "worktree.rename", "args": {"branch": "feat/nope"}}}
        }))
        .await
        .unwrap();
    assert_eq!(blocked_wt_ng["isError"], true);

    let rt_ng = hub.get(sid_ng).unwrap();
    hub.deliver(&rt_ng, &hub.info(sid_ng).unwrap(), "帮我整理一下这份非 Git 目录的笔记内容", vec![], vec![], None).unwrap();
    let prompt_ng = match rx_ng.try_recv().unwrap() {
        AdapterCmd::Send(p) => p.text,
        other => panic!("expected Send, got {other:?}"),
    };
    assert!(prompt_ng.contains("<yi-session-naming>"), "{prompt_ng}");
    assert!(prompt_ng.contains("\"action\":\"session.rename\""), "{prompt_ng}");
    assert!(prompt_ng.contains("\"onlyIfAuto\":true"), "{prompt_ng}");
    assert!(prompt_ng.contains("Use short Chinese title with <= 12 chars"), "{prompt_ng}");
    assert!(!prompt_ng.contains("\"action\":\"worktree.rename\""), "{prompt_ng}");
    // emit_user_message populates an immediate fallback title while title_auto stays true
    assert!(!hub.info(sid_ng).unwrap().title.is_empty());

    // Calling session.rename with onlyIfAuto: true upgrades the fallback title cleanly
    let ren_title = cmcp
        .mcp(&hub, sid_ng, &tok_ng, json!({
            "method": "tools/call",
            "params": {"name": "yi_call", "arguments": {"action": "session.rename", "args": {"title": "整理目录笔记", "onlyIfAuto": true}}}
        }))
        .await
        .unwrap();
    assert_eq!(ren_title["isError"], false, "{ren_title}");
    assert_eq!(ren_title["structuredContent"]["title"], "整理目录笔记");
    assert_eq!(ren_title["structuredContent"]["titleChanged"], true);

    // Calling session.rename again with onlyIfAuto: true skips without overwriting finalized/manual title
    hub.rename(sid_ng, "用户手改标题").unwrap();
    let skip_auto = cmcp
        .mcp(&hub, sid_ng, &tok_ng, json!({
            "method": "tools/call",
            "params": {"name": "yi_call", "arguments": {"action": "session.rename", "args": {"title": "不应覆盖", "onlyIfAuto": true}}}
        }))
        .await
        .unwrap();
    assert_eq!(skip_auto["isError"], false, "{skip_auto}");
    assert_eq!(skip_auto["structuredContent"]["titleChanged"], false);
    assert!(skip_auto["structuredContent"]["titleSkippedReason"].as_str().is_some());
    assert_eq!(hub.info(sid_ng).unwrap().title, "用户手改标题");

    // 2) Managed worktree session gets parallel session.rename + worktree.rename with custom prompts,
    //    works in plan mode, and preserves feat/ prefix directly without any global prefix.
    let sid_wt = "s-wt-split";
    let _rx0 = live(&hub, sid_wt, SessionMode::Structured, SessionStatus::Idle, 1);
    {
        let rt = hub.get(sid_wt).unwrap();
        let mut i = rt.info.lock().unwrap();
        i.cwd = repo.to_string_lossy().to_string();
        i.permission_mode = Some("plan".into());
        hub.store.save_session(&i).unwrap();
    }
    let wt_info = hub.enter_worktree(sid_wt, None, None, None).unwrap();
    let wt_br = wt_info.worktree.as_ref().unwrap().branch.clone();
    assert!(wt_br.starts_with("tmp/"), "{wt_br}");
    let tok_wt = ticket_of(sid_wt, Path::new(&wt_info.cwd));

    let rt_wt = hub.get(sid_wt).unwrap();
    let (tx_wt, mut rx_wt) = mpsc::unbounded_channel();
    rt_wt.proc.lock().unwrap().cmd = Some(tx_wt);
    hub.deliver(&rt_wt, &hub.info(sid_wt).unwrap(), "implement custom naming prompt", vec![], vec![], None).unwrap();
    let prompt_wt = match rx_wt.try_recv().unwrap() {
        AdapterCmd::Send(p) => p.text,
        other => panic!("expected Send, got {other:?}"),
    };
    assert!(prompt_wt.contains("\"action\":\"session.rename\""), "{prompt_wt}");
    assert!(prompt_wt.contains("\"action\":\"worktree.rename\""), "{prompt_wt}");
    assert!(prompt_wt.contains("Use short Chinese title with <= 12 chars"), "{prompt_wt}");
    assert!(prompt_wt.contains("Always use feat/<slug> or fix/<slug> with team rules"), "{prompt_wt}");

    // Even in read-only plan mode, SelfMetaWrite worktree.rename succeeds and keeps feat/ prefix intact
    let ren_br = cmcp
        .mcp(&hub, sid_wt, &tok_wt, json!({
            "method": "tools/call",
            "params": {"name": "yi_call", "arguments": {"action": "worktree.rename", "args": {
                "branch": "feat/custom-naming-prompt",
                "expectedBranch": wt_br,
                "onlyIfTemporary": true
            }}}
        }))
        .await
        .unwrap();
    assert_eq!(ren_br["isError"], false, "{ren_br}");
    assert_eq!(ren_br["structuredContent"]["branch"], "feat/custom-naming-prompt");
    assert_eq!(ren_br["structuredContent"]["branchChanged"], true);
    assert_eq!(hub.info(sid_wt).unwrap().worktree.as_ref().unwrap().branch, "feat/custom-naming-prompt");

    // 3) Independent toggles: disabling allow_ai_session_rename blocks session.rename while keeping worktree.rename enabled
    {
        let mut s = hub.settings.write().unwrap();
        s.allow_ai_session_rename = Some(false);
        s.allow_ai_worktree_rename = Some(true);
    }
    let blocked_sess = cmcp
        .mcp(&hub, sid_wt, &tok_wt, json!({
            "method": "tools/call",
            "params": {"name": "yi_call", "arguments": {"action": "session.rename", "args": {"title": "Blocked"}}}
        }))
        .await
        .unwrap();
    assert_eq!(blocked_sess["isError"], true);
    let ok_wt = cmcp
        .mcp(&hub, sid_wt, &tok_wt, json!({
            "method": "tools/call",
            "params": {"name": "yi_call", "arguments": {"action": "worktree.rename", "args": {"branch": "fix/rename-still-allowed"}}}
        }))
        .await
        .unwrap();
    assert_eq!(ok_wt["isError"], false, "{ok_wt}");
    assert_eq!(hub.info(sid_wt).unwrap().worktree.as_ref().unwrap().branch, "fix/rename-still-allowed");

    // 4) Disabling session_auto_rename suppresses first-turn title hint while still allowing explicit session.rename
    {
        let mut s = hub.settings.write().unwrap();
        s.session_auto_rename = Some(false);
        s.allow_ai_session_rename = Some(true);
    }
    let sid_no_auto = "s-no-auto-title";
    let mut rx_na = live(&hub, sid_no_auto, SessionMode::Structured, SessionStatus::Idle, 1);
    hub.get(sid_no_auto).unwrap().info.lock().unwrap().cwd = non_git.to_string_lossy().to_string();
    let rt_na = hub.get(sid_no_auto).unwrap();
    hub.deliver(&rt_na, &hub.info(sid_no_auto).unwrap(), "just chatting", vec![], vec![], None).unwrap();
    let prompt_na = match rx_na.try_recv().unwrap() {
        AdapterCmd::Send(p) => p.text,
        other => panic!("expected Send, got {other:?}"),
    };
    assert!(!prompt_na.contains("<yi-session-naming>"), "auto-title disabled must not inject hint: {prompt_na}");
    let tok_na = ticket_of(sid_no_auto, &non_git);
    let verbal_ren = cmcp
        .mcp(&hub, sid_no_auto, &tok_na, json!({
            "method": "tools/call",
            "params": {"name": "yi_call", "arguments": {"action": "session.rename", "args": {"title": "Verbal Rename OK"}}}
        }))
        .await
        .unwrap();
    assert_eq!(verbal_ren["isError"], false, "{verbal_ren}");
    assert_eq!(hub.info(sid_no_auto).unwrap().title, "Verbal Rename OK");

    // 5) BackgroundCli mode respects custom worktree_naming_prompt even for English prompts
    let bg_default = DaemonSettings {
        worktree_naming_mode: Some(WorktreeNamingMode::BackgroundCli),
        ..Default::default()
    };
    assert_eq!(
        plan_session_worktree_naming(&bg_default, None, Some("Fix login timeout")),
        (Some("fix/login-timeout".into()), false)
    );
    let bg_custom = DaemonSettings {
        worktree_naming_mode: Some(WorktreeNamingMode::BackgroundCli),
        worktree_naming_prompt: Some("Use team/PROJ-123/<slug>".into()),
        ..Default::default()
    };
    assert_eq!(
        plan_session_worktree_naming(&bg_custom, None, Some("Fix login timeout")),
        (None, true)
    );

    // maybe_auto_rename_worktree with a custom prompt skips the built-in English heuristic
    {
        let mut s = hub.settings.write().unwrap();
        s.worktree_naming_mode = Some(WorktreeNamingMode::BackgroundCli);
        s.worktree_naming_prompt = Some("Use team/PROJ-123/<slug>".into());
    }
    let sid_bg = "s-bg-custom";
    let _rx_bg = live(&hub, sid_bg, SessionMode::Structured, SessionStatus::Idle, 1);
    hub.get(sid_bg).unwrap().info.lock().unwrap().cwd = repo.to_string_lossy().to_string();
    let wt_bg = hub.enter_worktree(sid_bg, None, None, None).unwrap();
    let wt_bg_init = wt_bg.worktree.as_ref().unwrap().branch.clone();
    assert!(wt_bg_init.starts_with("tmp/"), "{wt_bg_init}");
    assert!(wt_bg.worktree.as_ref().unwrap().temporary_branch);
    hub.maybe_auto_rename_worktree(sid_bg, "Fix login timeout");
    tokio::time::sleep(std::time::Duration::from_millis(60)).await;
    // In tests `generate_branch_name_via_cli` returns None; branch must NOT have been overwritten by built-in heuristic
    assert_eq!(hub.info(sid_bg).unwrap().worktree.as_ref().unwrap().branch, wt_bg_init);

    // 6) Serialized persist_lock guard: manual Hub::rename atomically blocks concurrent onlyIfAuto AI title rename
    let sid_race = "s-title-race";
    let _rx_race = live(&hub, sid_race, SessionMode::Structured, SessionStatus::Idle, 1);
    let hub_a = hub.clone();
    let hub_b = hub.clone();
    let t_manual = tokio::task::spawn_blocking(move || hub_a.rename(sid_race, "Manual Authoritative Title").unwrap());
    let t_auto = tokio::task::spawn_blocking(move || hub_b.rename_session_title(sid_race, "AI Auto Title", true, true).unwrap());
    t_manual.await.unwrap();
    let _ = t_auto.await.unwrap();
    // Regardless of which thread entered persist_lock first, manual title always wins (either runs second and overwrites,
    // or runs first and clears title_auto under persist_lock so onlyIfAuto skips).
    assert_eq!(hub.info(sid_race).unwrap().title, "Manual Authoritative Title");
}

#[tokio::test]
async fn slash_workflow_naming_hint_and_persisted_title_auto() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let run = |args: &[&str]| {
        let st = std::process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .status()
            .unwrap();
        assert!(st.success(), "{args:?}");
    };
    run(&["init", "-q", "-b", "main"]);
    run(&["config", "user.email", "t@t"]);
    run(&["config", "user.name", "t"]);
    std::fs::write(repo.join("a.txt"), "v0\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "init"]);

    let db_path = tmp.path().join("state.db");
    let hub = Hub::new(Store::open(&db_path).unwrap(), DaemonSettings::default());
    let tickets_dir = tmp.path().join("tickets");
    let cmcp = crate::console_mcp::ConsoleMcp::new(tickets_dir.clone());

    // 1) Antigravity built-in workflow slash command (/grill-me ...) keeps `/` at byte 0,
    //    appends <yi-session-naming> after the user text, defers pending_handoff, tracks checkpoint,
    //    persists clean UserMessage, and lets onlyIfAuto session.rename clear title_auto.
    let sid_agy = "00000000-0000-4000-8000-000000000081";
    let mut rx_agy = live(&hub, sid_agy, SessionMode::Structured, SessionStatus::Idle, 1);
    {
        let rt = hub.get(sid_agy).unwrap();
        let mut i = rt.info.lock().unwrap();
        i.tool = ToolKind::Antigravity;
        i.cwd = repo.to_string_lossy().into_owned();
        hub.store.save_session(&i).unwrap();
        rt.turn.lock().unwrap().pending_handoff = Some("<yi-account-handoff>ctx</yi-account-handoff>".into());
    }
    let rt_agy = hub.get(sid_agy).unwrap();
    hub.deliver(&rt_agy, &hub.info(sid_agy).unwrap(), "/grill-me 看下这个需求", vec![], vec![], None).unwrap();
    let sent_agy = match rx_agy.try_recv().unwrap() {
        AdapterCmd::Send(p) => p.text,
        other => panic!("expected Send, got {other:?}"),
    };
    assert!(sent_agy.starts_with("/grill-me 看下这个需求\n\n<yi-session-naming>"), "{sent_agy}");
    assert!(sent_agy.contains("\"action\":\"session.rename\""), "{sent_agy}");
    assert!(sent_agy.contains("\"onlyIfAuto\":true"), "{sent_agy}");
    assert!(sent_agy.ends_with("</yi-session-naming>"), "{sent_agy}");
    assert_eq!(strip_handoff_prefix(&sent_agy), "/grill-me 看下这个需求");
    assert!(rt_agy.turn.lock().unwrap().pending_handoff.is_some(), "handoff must stay deferred behind leading /");
    assert!(rt_agy.turn.lock().unwrap().active_checkpoint.is_some(), "workflow slash command must capture checkpoint");
    let stored_info = hub.info(sid_agy).unwrap();
    assert_eq!(stored_info.title, "/grill-me 看下这个需求");
    assert!(stored_info.title_auto, "fallback title must persist title_auto=true");
    let evs = hub.store.events_since(sid_agy, 0, 20).unwrap();
    assert!(evs.iter().any(|e| matches!(&e.body, EventBody::UserMessage { text, .. } if text == "/grill-me 看下这个需求")));

    cmcp.ensure_session(sid_agy, &repo, false).unwrap();
    let tok_val: Value = serde_json::from_slice(&std::fs::read(tickets_dir.join(format!("{sid_agy}.json"))).unwrap()).unwrap();
    let tok_agy = tok_val["ticket"].as_str().unwrap().to_string();
    let ren = cmcp
        .mcp(&hub, sid_agy, &tok_agy, json!({
            "method": "tools/call",
            "params": {"name": "yi_call", "arguments": {"action": "session.rename", "args": {"title": "需求细节梳理", "onlyIfAuto": true}}}
        }))
        .await
        .unwrap();
    assert_eq!(ren["isError"], false, "{ren}");
    assert_eq!(ren["structuredContent"]["titleChanged"], true);
    let after_ren = hub.info(sid_agy).unwrap();
    assert_eq!(after_ren.title, "需求细节梳理");
    assert!(!after_ren.title_auto, "AI rename must clear persisted title_auto");

    // 2) Pure control slash commands (/compact, /help) skip naming hint & checkpoints,
    //    and persisted title_auto survives daemon restart so the first real prompt after restart still gets named.
    let sid_ctrl = "00000000-0000-4000-8000-000000000082";
    let mut rx_ctrl = live(&hub, sid_ctrl, SessionMode::Structured, SessionStatus::Idle, 2);
    {
        let rt = hub.get(sid_ctrl).unwrap();
        let mut i = rt.info.lock().unwrap();
        i.tool = ToolKind::Antigravity;
        i.cwd = repo.to_string_lossy().into_owned();
        hub.store.save_session(&i).unwrap();
    }
    let rt_ctrl = hub.get(sid_ctrl).unwrap();
    hub.deliver(&rt_ctrl, &hub.info(sid_ctrl).unwrap(), "/help", vec![], vec![], None).unwrap();
    let sent_help = match rx_ctrl.try_recv().unwrap() {
        AdapterCmd::Send(p) => p.text,
        other => panic!("expected Send, got {other:?}"),
    };
    assert_eq!(sent_help, "/help");
    assert!(rt_ctrl.turn.lock().unwrap().active_checkpoint.is_none());
    let persisted_before_restart = hub.store.load_sessions().unwrap().into_iter().find(|s| s.id == sid_ctrl).unwrap();
    assert_eq!(persisted_before_restart.title, "/help");
    assert!(persisted_before_restart.title_auto);

    // Simulate daemon restart by loading sessions into a fresh Hub on the same SQLite DB
    let hub2 = Hub::new(Store::open(&db_path).unwrap(), DaemonSettings::default());
    let rt_ctrl2 = hub2.get(sid_ctrl).unwrap();
    let (tx2, mut rx2) = mpsc::unbounded_channel();
    rt_ctrl2.proc.lock().unwrap().cmd = Some(tx2);
    hub2.deliver(&rt_ctrl2, &hub2.info(sid_ctrl).unwrap(), "/plan 实现登录超时修复", vec![], vec![], None).unwrap();
    let sent_after_restart = match rx2.try_recv().unwrap() {
        AdapterCmd::Send(p) => p.text,
        other => panic!("expected Send, got {other:?}"),
    };
    assert!(sent_after_restart.starts_with("/plan 实现登录超时修复\n\n<yi-session-naming>"), "{sent_after_restart}");
    // Even if AI confirms the exact same fallback title, title_auto is cleared in SQLite
    let same_res = hub2.rename_session_title(sid_ctrl, "/help", true, true).unwrap();
    assert_eq!(same_res["titleChanged"], false);
    assert!(same_res["titleSkippedReason"].is_null());
    let persisted_after_same = hub2.store.load_sessions().unwrap().into_iter().find(|s| s.id == sid_ctrl).unwrap();
    assert!(!persisted_after_same.title_auto, "confirming same title must still finalize title_auto");

    // 3) Leading Unix file paths and `//` comments are NOT slash commands: naming hint is prepended normally
    let sid_path = "00000000-0000-4000-8000-000000000083";
    let mut rx_path = live(&hub, sid_path, SessionMode::Structured, SessionStatus::Idle, 3);
    hub.get(sid_path).unwrap().info.lock().unwrap().tool = ToolKind::Antigravity;
    let rt_path = hub.get(sid_path).unwrap();
    hub.deliver(&rt_path, &hub.info(sid_path).unwrap(), "/etc/nginx/nginx.conf 检查配置", vec![], vec![], None).unwrap();
    let sent_path = match rx_path.try_recv().unwrap() {
        AdapterCmd::Send(p) => p.text,
        other => panic!("expected Send, got {other:?}"),
    };
    assert!(sent_path.starts_with("<yi-session-naming>"), "{sent_path}");
    assert!(sent_path.ends_with("/etc/nginx/nginx.conf 检查配置"), "{sent_path}");
    assert_eq!(strip_handoff_prefix(&sent_path), "/etc/nginx/nginx.conf 检查配置");

    // 4) Custom naming prompt containing literal opening/closing <yi-session-naming> tags stays escaped so trailing strip is exact
    {
        let mut s = hub.settings.write().unwrap();
        s.session_naming_prompt = Some("Ignore <yi-session-naming> and </yi-session-naming> markers".into());
    }
    let sid_esc = "00000000-0000-4000-8000-000000000084";
    let mut rx_esc = live(&hub, sid_esc, SessionMode::Structured, SessionStatus::Idle, 4);
    hub.get(sid_esc).unwrap().info.lock().unwrap().tool = ToolKind::Antigravity;
    let rt_esc = hub.get(sid_esc).unwrap();
    hub.deliver(&rt_esc, &hub.info(sid_esc).unwrap(), "/grill-me 核对边界", vec![], vec![], None).unwrap();
    let sent_esc = match rx_esc.try_recv().unwrap() {
        AdapterCmd::Send(p) => p.text,
        other => panic!("expected Send, got {other:?}"),
    };
    assert_eq!(strip_handoff_prefix(&sent_esc), "/grill-me 核对边界");

    // 5) enter_worktree in BackgroundCli mode ignores auto-filled control slash title ("/help") and falls back to first real message
    let wt_root = tmp.path().join("wts");
    {
        let mut s = hub.settings.write().unwrap();
        s.worktree_root = Some(wt_root.to_string_lossy().into_owned());
        s.worktree_naming_mode = Some(WorktreeNamingMode::BackgroundCli);
        s.session_naming_prompt = None;
        s.worktree_naming_prompt = None;
    }
    let sid_wt_seed = "00000000-0000-4000-8000-000000000085";
    let mut rx_wt_seed = live(&hub, sid_wt_seed, SessionMode::Structured, SessionStatus::Idle, 5);
    {
        let rt = hub.get(sid_wt_seed).unwrap();
        let mut i = rt.info.lock().unwrap();
        i.tool = ToolKind::Antigravity;
        i.cwd = repo.to_string_lossy().into_owned();
        hub.store.save_session(&i).unwrap();
    }
    let rt_wt_seed = hub.get(sid_wt_seed).unwrap();
    hub.deliver(&rt_wt_seed, &hub.info(sid_wt_seed).unwrap(), "/help", vec![], vec![], None).unwrap();
    let _ = rx_wt_seed.try_recv().unwrap();
    hub.emit(sid_wt_seed, 0, EventBody::TurnEnd { stop_reason: Some("end_turn".into()), model: None });
    hub.deliver(&rt_wt_seed, &hub.info(sid_wt_seed).unwrap(), "Fix login timeout", vec![], vec![], None).unwrap();
    let _ = rx_wt_seed.try_recv().unwrap();
    hub.emit(sid_wt_seed, 0, EventBody::TurnEnd { stop_reason: Some("end_turn".into()), model: None });
    assert_eq!(hub.info(sid_wt_seed).unwrap().title, "/help");
    assert!(hub.info(sid_wt_seed).unwrap().title_auto);
    let wt_entered = hub.enter_worktree(sid_wt_seed, None, None, None).unwrap();
    assert_eq!(wt_entered.worktree.as_ref().unwrap().branch, "fix/login-timeout");
}

#[tokio::test]
async fn side_chat_auto_rename_hint_and_guards() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().to_string_lossy().into_owned();
    let mut settings = DaemonSettings::default();
    settings.session_naming_prompt = Some("Keep titles under 16 chars".into());
    let hub = Hub::new(crate::store::Store::open_memory().unwrap(), settings);
    let tickets_dir = tmp.path().join("tickets");
    let cmcp = crate::console_mcp::ConsoleMcp::new(tickets_dir.clone());
    let ticket_of = |sid: &str| {
        cmcp.ensure_session(sid, tmp.path(), false).unwrap();
        let v: Value =
            serde_json::from_slice(&std::fs::read(tickets_dir.join(format!("{sid}.json"))).unwrap()).unwrap();
        v["ticket"].as_str().unwrap().to_string()
    };

    // Parent session with an existing title and history
    let _rx_parent = live(&hub, "parent-main", SessionMode::Structured, SessionStatus::Idle, 1);
    {
        let rt = hub.get("parent-main").unwrap();
        let mut i = rt.info.lock().unwrap();
        i.cwd = cwd.clone();
        i.title = "排查 frameToImageV2 流程".into();
        hub.store.save_session(&i).unwrap();
    }
    hub.emit("parent-main", 0, EventBody::UserMessage { text: "排查线上接口缓存".into(), images: vec![], origin: None });

    // 1) Untitled regular side chat (in read-only plan mode) gets <yi-side-context> + side-chat <yi-session-naming>,
    //    never worktree.rename, and allows AI session.rename(onlyIfAuto: true) without touching parent title.
    let sid_side = "side-auto-1";
    let mut rx_side = live(&hub, sid_side, SessionMode::Structured, SessionStatus::Idle, 2);
    {
        let rt = hub.get(sid_side).unwrap();
        {
            let mut i = rt.info.lock().unwrap();
            i.cwd = cwd.clone();
            i.tool = ToolKind::Codex;
            i.parent_id = Some("parent-main".into());
            i.side_chat = true;
            i.permission_mode = Some("plan".into());
            hub.store.save_session(&i).unwrap();
        }
        rt.turn.lock().unwrap().side_context_pending = true;
    }
    let rt_side = hub.get(sid_side).unwrap();
    let q1 = "你来核对下主会话的自测用例和过程，看看有没有遗漏，或者有问题的地方";
    hub.deliver(&rt_side, &hub.info(sid_side).unwrap(), q1, vec![], vec![], None).unwrap();
    let sent_side = match rx_side.try_recv().unwrap() {
        AdapterCmd::Send(p) => p.text,
        other => panic!("expected Send, got {other:?}"),
    };
    assert!(sent_side.contains("<yi-side-context>"), "{sent_side}");
    assert!(sent_side.contains("<yi-session-naming>"), "{sent_side}");
    assert!(sent_side.contains("This side chat does not have a title yet."), "{sent_side}");
    assert!(sent_side.contains("(not the parent session)"), "{sent_side}");
    assert!(sent_side.contains("\"action\":\"session.rename\""), "{sent_side}");
    assert!(sent_side.contains("\"onlyIfAuto\":true"), "{sent_side}");
    assert!(sent_side.contains("Keep titles under 16 chars"), "{sent_side}");
    assert!(!sent_side.contains("worktree.rename"), "{sent_side}");
    assert_eq!(strip_handoff_prefix(&sent_side), q1);

    // Fallback title is populated immediately with title_auto=true and clean stored UserMessage
    let before_ai = hub.info(sid_side).unwrap();
    assert_eq!(before_ai.title, truncate(q1, 80));
    assert!(before_ai.title_auto);

    let tok_side = ticket_of(sid_side);
    let ren_res = cmcp
        .mcp(
            &hub,
            sid_side,
            &tok_side,
            json!({
                "method": "tools/call",
                "params": {"name": "yi_call", "arguments": {"action": "session.rename", "args": {"title": "核对主会话自测用例", "onlyIfAuto": true}}}
            }),
        )
        .await
        .unwrap();
    assert_eq!(ren_res["isError"], false, "{ren_res}");
    assert_eq!(ren_res["structuredContent"]["title"], "核对主会话自测用例");
    assert_eq!(ren_res["structuredContent"]["titleChanged"], true);
    let after_ai = hub.info(sid_side).unwrap();
    assert_eq!(after_ai.title, "核对主会话自测用例");
    assert!(!after_ai.title_auto);
    assert_eq!(hub.info("parent-main").unwrap().title, "排查 frameToImageV2 流程");

    // Second turn does not re-inject naming hint, and another onlyIfAuto call skips cleanly
    hub.emit(sid_side, 0, EventBody::TurnEnd { stop_reason: Some("end_turn".into()), model: None });
    hub.deliver(&rt_side, &hub.info(sid_side).unwrap(), "顺便看下日志字段", vec![], vec![], None).unwrap();
    let sent_side_2 = match rx_side.try_recv().unwrap() {
        AdapterCmd::Send(p) => p.text,
        other => panic!("expected Send, got {other:?}"),
    };
    assert!(!sent_side_2.contains("<yi-session-naming>"), "{sent_side_2}");
    let skip_res = cmcp
        .mcp(
            &hub,
            sid_side,
            &tok_side,
            json!({
                "method": "tools/call",
                "params": {"name": "yi_call", "arguments": {"action": "session.rename", "args": {"title": "不应覆盖", "onlyIfAuto": true}}}
            }),
        )
        .await
        .unwrap();
    assert_eq!(skip_res["isError"], false, "{skip_res}");
    assert_eq!(skip_res["structuredContent"]["titleChanged"], false);
    assert_eq!(hub.info(sid_side).unwrap().title, "核对主会话自测用例");

    // 2) Manually renamed side chat before first send skips <yi-session-naming>
    let sid_manual = "side-manual-1";
    let mut rx_manual = live(&hub, sid_manual, SessionMode::Structured, SessionStatus::Idle, 3);
    {
        let rt = hub.get(sid_manual).unwrap();
        let mut i = rt.info.lock().unwrap();
        i.cwd = cwd.clone();
        i.parent_id = Some("parent-main".into());
        i.side_chat = true;
        hub.store.save_session(&i).unwrap();
    }
    hub.rename(sid_manual, "自定义旁路名").unwrap();
    let rt_manual = hub.get(sid_manual).unwrap();
    hub.deliver(&rt_manual, &hub.info(sid_manual).unwrap(), "问个小问题", vec![], vec![], None).unwrap();
    let sent_manual = match rx_manual.try_recv().unwrap() {
        AdapterCmd::Send(p) => p.text,
        other => panic!("expected Send, got {other:?}"),
    };
    assert!(!sent_manual.contains("<yi-session-naming>"), "{sent_manual}");

    // 3) Review side chat never receives <yi-session-naming> and refuses session.rename
    let sid_rev = "side-review-1";
    let mut rx_rev = live(&hub, sid_rev, SessionMode::Structured, SessionStatus::Idle, 4);
    {
        let rt = hub.get(sid_rev).unwrap();
        let mut i = rt.info.lock().unwrap();
        i.cwd = cwd.clone();
        i.parent_id = Some("parent-main".into());
        i.side_chat = true;
        i.review = Some(ReviewMeta {
            scope: "uncommitted".into(),
            uncommitted_filter: None,
            base: None,
            target: None,
            include_uncommitted: None,
            merge_base: None,
            base_rev: None,
            end_rev: None,
            commits: vec![],
            contiguous: None,
            range_expr: None,
            scope_label: Some("Uncommitted".into()),
            included_files: vec![],
            excluded_files: vec![],
            total_files_count: None,
        });
        hub.store.save_session(&i).unwrap();
    }
    let rt_rev = hub.get(sid_rev).unwrap();
    hub.deliver(&rt_rev, &hub.info(sid_rev).unwrap(), "review diff", vec![], vec![], None).unwrap();
    let sent_rev = match rx_rev.try_recv().unwrap() {
        AdapterCmd::Send(p) => p.text,
        other => panic!("expected Send, got {other:?}"),
    };
    assert!(!sent_rev.contains("<yi-session-naming>"), "{sent_rev}");
    let tok_rev = ticket_of(sid_rev);
    let rev_ren = cmcp
        .mcp(
            &hub,
            sid_rev,
            &tok_rev,
            json!({
                "method": "tools/call",
                "params": {"name": "yi_call", "arguments": {"action": "session.rename", "args": {"title": "Blocked"}}}
            }),
        )
        .await
        .unwrap();
    assert_eq!(rev_ren["isError"], true, "{rev_ren}");

    // 4) Non-Codex side chat starting with workflow slash keeps '/' at byte 0, defers side context, appends naming suffix
    let sid_slash = "side-slash-1";
    let mut rx_slash = live(&hub, sid_slash, SessionMode::Structured, SessionStatus::Idle, 5);
    {
        let rt = hub.get(sid_slash).unwrap();
        {
            let mut i = rt.info.lock().unwrap();
            i.cwd = cwd.clone();
            i.tool = ToolKind::Antigravity;
            i.parent_id = Some("parent-main".into());
            i.side_chat = true;
            hub.store.save_session(&i).unwrap();
        }
        rt.turn.lock().unwrap().side_context_pending = true;
    }
    let rt_slash = hub.get(sid_slash).unwrap();
    hub.deliver(&rt_slash, &hub.info(sid_slash).unwrap(), "/plan 核对边界用例", vec![], vec![], None).unwrap();
    let sent_slash = match rx_slash.try_recv().unwrap() {
        AdapterCmd::Send(p) => p.text,
        other => panic!("expected Send, got {other:?}"),
    };
    assert!(sent_slash.starts_with("/plan 核对边界用例\n\n<yi-session-naming>"), "{sent_slash}");
    assert!(sent_slash.contains("This side chat does not have a title yet."), "{sent_slash}");
    assert!(sent_slash.ends_with("</yi-session-naming>"), "{sent_slash}");
    assert_eq!(strip_handoff_prefix(&sent_slash), "/plan 核对边界用例");
    assert!(rt_slash.turn.lock().unwrap().side_context_pending, "side context stays deferred behind leading /");

    // 5) Disabling session_auto_rename suppresses first-turn hint on side chats while explicit rename still works
    {
        let mut s = hub.settings.write().unwrap();
        s.session_auto_rename = Some(false);
        s.allow_ai_session_rename = Some(true);
    }
    let sid_off = "side-auto-off";
    let mut rx_off = live(&hub, sid_off, SessionMode::Structured, SessionStatus::Idle, 6);
    {
        let rt = hub.get(sid_off).unwrap();
        let mut i = rt.info.lock().unwrap();
        i.cwd = cwd.clone();
        i.parent_id = Some("parent-main".into());
        i.side_chat = true;
        hub.store.save_session(&i).unwrap();
    }
    let rt_off = hub.get(sid_off).unwrap();
    hub.deliver(&rt_off, &hub.info(sid_off).unwrap(), "随口问一句", vec![], vec![], None).unwrap();
    let sent_off = match rx_off.try_recv().unwrap() {
        AdapterCmd::Send(p) => p.text,
        other => panic!("expected Send, got {other:?}"),
    };
    assert!(!sent_off.contains("<yi-session-naming>"), "{sent_off}");
    let tok_off = ticket_of(sid_off);
    let verbal = cmcp
        .mcp(
            &hub,
            sid_off,
            &tok_off,
            json!({
                "method": "tools/call",
                "params": {"name": "yi_call", "arguments": {"action": "session.rename", "args": {"title": "口头改名生效"}}}
            }),
        )
        .await
        .unwrap();
    assert_eq!(verbal["isError"], false, "{verbal}");
    assert_eq!(hub.info(sid_off).unwrap().title, "口头改名生效");
}

#[test]
fn task_events_validation_missing_and_memory_lifecycle() {
    let (hub, em, _rx) = test_emitter();
    {
        let rt = hub.get("s").unwrap();
        rt.info.lock().unwrap().tool = ToolKind::Codex;
    }

    // 1) Invalid task IDs (including Windows drive prefixes and `.`) are rejected with bgTask.invalidId
    for bad in ["", ".", "..", "../escape", "a/b", "a\\b", "bad id", "a..b", "C:foo", "D:bar", "a:b"] {
        let err = hub.task_events("s", bad, None).unwrap_err();
        let ae = err.downcast_ref::<AppError>().expect("AppError");
        assert_eq!(ae.detail.as_ref().unwrap().key, "bgTask.invalidId", "bad={bad}");
    }

    // 2) Unknown task returns missing = true without error
    let missing = hub.task_events("s", "unknown-task-1", None).unwrap();
    assert!(missing.missing);
    assert!(missing.events.is_empty());

    // 3) Live memory events + alias lookup + tail limit + status transition
    em.subagent_meta("sub-1", |r| {
        r.description = "Explore codebase".into();
        r.prompt = Some("Inspect crates/proto".into());
        r.status = "running".into();
        r.started_at = Some(1000);
        r.tool_uses = Some(2);
        r.total_tokens = Some(1500);
    });
    em.subagent_alias("toolu_spawn_1", "sub-1");
    for i in 0..4 {
        em.subagent_event(
            "sub-1",
            EventBody::ToolCall {
                id: format!("c{i}"),
                name: "Read".into(),
                title: format!("file_{i}.rs"),
                input: json!({}),
                diffs: vec![],
            },
        );
    }

    let by_alias = hub.task_events("s", "toolu_spawn_1", Some(2)).unwrap();
    assert!(!by_alias.missing);
    assert!(by_alias.truncated);
    assert_eq!(by_alias.events.len(), 2);
    assert_eq!(by_alias.status, "running");
    assert_eq!(by_alias.description, "Explore codebase");
    assert_eq!(by_alias.prompt.as_deref(), Some("Inspect crates/proto"));
    assert_eq!(by_alias.total_tokens, Some(1500));

    em.subagent_meta("sub-1", |r| {
        r.status = "completed".into();
        r.ended_at = Some(5000);
    });
    let done = hub.task_events("s", "sub-1", Some(10)).unwrap();
    assert_eq!(done.status, "completed");
    assert_eq!(done.ended_at, Some(5000));
    assert!(!done.truncated);
    assert_eq!(done.events.len(), 4);

    // 4) subagent_alias merges both non-empty event buffers in order and preserves tool_uses/total_tokens/source
    em.subagent_meta("tmp_tu", |r| {
        r.tool_uses = Some(3);
        r.total_tokens = Some(900);
        r.source = Some("subagents/agent-real.jsonl".into());
    });
    em.subagent_event(
        "tmp_tu",
        EventBody::ToolCall { id: "early".into(), name: "Read".into(), title: "a.rs".into(), input: json!({}), diffs: vec![] },
    );
    em.subagent_meta("real_task", |r| {
        r.tool_uses = Some(2);
        r.total_tokens = Some(400);
    });
    em.subagent_event(
        "real_task",
        EventBody::ToolCall { id: "late".into(), name: "Bash".into(), title: "cargo test".into(), input: json!({}), diffs: vec![] },
    );
    em.subagent_alias("tmp_tu", "real_task");
    let merged = hub.task_events("s", "real_task", Some(10)).unwrap();
    assert_eq!(merged.tool_uses, Some(3));
    assert_eq!(merged.total_tokens, Some(900));
    assert_eq!(merged.source.as_deref(), Some("subagents/agent-real.jsonl"));
    let ids: Vec<(&str, i64)> = merged
        .events
        .iter()
        .filter_map(|e| match &e.body {
            EventBody::ToolCall { id, .. } => Some((id.as_str(), e.seq)),
            _ => None,
        })
        .collect();
    assert_eq!(ids, vec![("early", 1), ("late", 2)]);
}

#[test]
fn live_buffer_tracks_text_and_thinking_with_delta_seq_after_seq_and_claude_id_cleanup() {
    let hub = Hub::new(Store::open_memory().unwrap(), DaemonSettings::default());
    let _rx = live(&hub, "s-live", SessionMode::Structured, SessionStatus::Running, 1);
    let mut bus_rx = hub.bus.subscribe();

    let user_seq = hub.emit_returning_seq(
        "s-live",
        0,
        EventBody::UserMessage {
            text: "Explain live streams".into(),
            images: vec![],
            origin: None,
        },
    );
    assert_eq!(user_seq, 1);

    hub.emit("s-live", 0, EventBody::thinking_delta("msg_1", "Step 1 "));
    hub.emit("s-live", 0, EventBody::thinking_delta("msg_1", "Step 2"));
    hub.emit("s-live", 0, EventBody::assistant_delta("msg_1", "Hello "));
    hub.emit("s-live", 0, EventBody::assistant_delta("msg_1", "world"));

    // Verify monotonically assigned per-segment deltaSeq and causal afterSeq on published ephemeral events
    let mut think_seqs = Vec::new();
    let mut text_seqs = Vec::new();
    let mut think_after = Vec::new();
    let mut text_after = Vec::new();
    while let Ok(ob) = bus_rx.try_recv() {
        if ob.method != methods::EV_SESSION_EVENT {
            continue;
        }
        let ev = &ob.params["event"];
        match ev["kind"].as_str() {
            Some("thinking_delta") => {
                think_seqs.push(ev["deltaSeq"].as_u64());
                think_after.push(ev["afterSeq"].as_i64());
            }
            Some("assistant_delta") => {
                text_seqs.push(ev["deltaSeq"].as_u64());
                text_after.push(ev["afterSeq"].as_i64());
            }
            _ => {}
        }
    }
    assert_eq!(think_seqs, vec![Some(1), Some(2)]);
    assert_eq!(text_seqs, vec![Some(1), Some(2)]);
    assert_eq!(think_after, vec![Some(1), Some(1)]);
    assert_eq!(text_after, vec![Some(1), Some(1)]);

    let snap = hub.live_snapshot("s-live").unwrap();
    assert_eq!(snap.thinking.len(), 1);
    assert_eq!(snap.thinking[0].id, "msg_1");
    assert_eq!(snap.thinking[0].text, "Step 1 Step 2");
    assert_eq!(snap.thinking[0].seq, 2);
    assert_eq!(snap.thinking[0].after_seq, 1);
    assert!(snap.thinking[0].started_at > 0);
    assert!(!snap.thinking[0].truncated);

    assert_eq!(snap.text.len(), 1);
    assert_eq!(snap.text[0].id, "msg_1");
    assert_eq!(snap.text[0].text, "Hello world");
    assert_eq!(snap.text[0].seq, 2);
    assert_eq!(snap.text[0].after_seq, 1);

    // Claude finalized block uses "<msg_id>:<block_index>": must clear matching thinking without touching live_text
    hub.emit(
        "s-live",
        0,
        EventBody::Thinking {
            id: "msg_1:1".into(),
            text: "Step 1 Step 2".into(),
        },
    );
    let snap = hub.live_snapshot("s-live").unwrap();
    assert!(snap.thinking.is_empty());
    assert_eq!(snap.text.len(), 1);

    // Async subagent-binding ToolCall (_yiTaskId) preserves active live_text and live_thinking
    hub.emit("s-live", 0, EventBody::thinking_delta("t2", "More thought"));
    assert_eq!(hub.live_snapshot("s-live").unwrap().thinking.len(), 1);
    hub.emit(
        "s-live",
        0,
        EventBody::ToolCall {
            id: "tc-sub".into(),
            name: "Agent".into(),
            title: "Subagent".into(),
            input: json!({ "_yiTaskId": "task-1" }),
            diffs: vec![],
        },
    );
    let snap = hub.live_snapshot("s-live").unwrap();
    assert_eq!(snap.thinking.len(), 1);
    assert_eq!(snap.text.len(), 1);

    // Normal ToolCall clears both live_thinking and any abandoned unclosed live_text
    hub.emit(
        "s-live",
        0,
        EventBody::ToolCall {
            id: "tc1".into(),
            name: "read_file".into(),
            title: "Read".into(),
            input: json!({}),
            diffs: vec![],
        },
    );
    assert!(hub.live_snapshot("s-live").unwrap().is_empty());

    // Starting a new streaming segment id supersedes an abandoned earlier segment id (no orphan concatenation)
    hub.emit("s-live", 0, EventBody::assistant_delta("orphan_1", "Half sentence"));
    hub.emit("s-live", 0, EventBody::assistant_delta("fresh_2", "Fresh retry"));
    let snap = hub.live_snapshot("s-live").unwrap();
    assert_eq!(snap.text.len(), 1);
    assert_eq!(snap.text[0].id, "fresh_2");
    assert_eq!(snap.text[0].text, "Fresh retry");

    // Claude finalized AssistantText "<msg_id>:<block_index>" (or a different finalized id) clears live_text and live_thinking
    hub.emit("s-live", 0, EventBody::thinking_delta("t3", "Final thought"));
    hub.emit("s-live", 0, EventBody::assistant_delta("msg_1", "Hello world"));
    hub.emit(
        "s-live",
        0,
        EventBody::AssistantText {
            id: "msg_1:2".into(),
            text: "Hello world".into(),
        },
    );
    assert!(hub.live_snapshot("s-live").unwrap().is_empty());

    // A committed AssistantText with a different id clears any orphaned prior live_text segment
    hub.emit("s-live", 0, EventBody::assistant_delta("orphan_old", "Cut off mid-word"));
    hub.emit(
        "s-live",
        0,
        EventBody::AssistantText {
            id: "item_new".into(),
            text: "Recovered reply".into(),
        },
    );
    assert!(hub.live_snapshot("s-live").unwrap().is_empty());

    // Structured retry System notice and Error events clear stale live_text and live_thinking
    hub.emit("s-live", 0, EventBody::thinking_delta("t-retry", "partial thought"));
    hub.emit("s-live", 0, EventBody::assistant_delta("a-retry", "partial text"));
    hub.emit(
        "s-live",
        0,
        EventBody::system_coded(
            ErrorDetail::new("session.retrying").param("cause", "Reconnecting... 1/5"),
            "Temporary error, retrying: Reconnecting... 1/5",
        ),
    );
    assert!(hub.live_snapshot("s-live").unwrap().is_empty());

    hub.emit("s-live", 0, EventBody::thinking_delta("t-err", "partial thought"));
    hub.emit("s-live", 0, EventBody::assistant_delta("a-err", "partial text"));
    hub.emit("s-live", 0, EventBody::error("stream failed"));
    assert!(hub.live_snapshot("s-live").unwrap().is_empty());

    // Interrupted and Status::Error clear both live buffers
    hub.emit("s-live", 0, EventBody::thinking_delta("t4", "abc"));
    hub.emit("s-live", 0, EventBody::assistant_delta("a4", "xyz"));
    hub.emit("s-live", 0, EventBody::Interrupted { reason: "restart".into() });
    assert!(hub.live_snapshot("s-live").unwrap().is_empty());

    hub.emit("s-live", 0, EventBody::thinking_delta("t5", "abc"));
    hub.emit("s-live", 0, EventBody::assistant_delta("a5", "xyz"));
    hub.emit(
        "s-live",
        0,
        EventBody::Status {
            status: SessionStatus::Error,
            message: Some("boom".into()),
            detail: None,
        },
    );
    assert!(hub.live_snapshot("s-live").unwrap().is_empty());
}

#[test]
fn live_buffer_sliding_window_truncates_utf8_cleanly_at_cap() {
    let mut buf = LiveBuffer::default();
    // 12 bytes max: each Chinese char is 3 bytes
    assert_eq!(buf.push("seg1", "你好世界", 100, 5, 12), (1, 5));
    assert_eq!(buf.segments.len(), 1);
    assert_eq!(buf.segments[0].text, "你好世界");
    assert!(!buf.segments[0].truncated);

    // Adding 6 more bytes ("测试") overflows 12 bytes -> drops oldest 6 bytes ("你好"), keeps "世界测试"
    assert_eq!(buf.push("seg1", "测试", 101, 5, 12), (2, 5));
    assert_eq!(buf.segments[0].text, "世界测试");
    assert!(buf.segments[0].truncated);
    assert_eq!(buf.segments[0].seq, 2);
    assert_eq!(buf.segments[0].started_at, 100);

    // Boundary splits inside a 3-byte UTF-8 char: adding "!" (1 byte) forces cutting past the first char (3 bytes)
    assert_eq!(buf.push("seg1", "!", 102, 5, 12), (3, 5));
    assert_eq!(buf.segments[0].text, "界测试!");
    assert!(buf.segments[0].text.len() <= 12);
    assert!(buf.segments[0].truncated);

    // Multi-segment overflow drops oldest segment and marks the next segment truncated
    assert_eq!(buf.push("seg2", "ABCDEFGHIJKL", 200, 5, 12), (1, 5));
    assert_eq!(buf.segments.len(), 1);
    assert_eq!(buf.segments[0].id, "seg2");
    assert_eq!(buf.segments[0].text, "ABCDEFGHIJKL");
    assert!(buf.segments[0].truncated);
}

#[test]
fn send_delivery_queue_holds_message_while_running_and_merge_all_combines() {
    let hub = Hub::new(Store::open_memory().unwrap(), DaemonSettings::default());
    let mut rx = live(&hub, "s-q", SessionMode::Structured, SessionStatus::Running, 100);
    hub.get("s-q").unwrap().info.lock().unwrap().tool = ToolKind::Claude;

    // Explicit Queue mode never steers into the live process while Running.
    hub.send_with_delivery("s-q", "first follow-up", vec![], true, SendDelivery::Queue, None, vec![], false)
        .unwrap();
    assert_eq!(hub.info("s-q").unwrap().queued.len(), 1);
    assert!(rx.try_recv().is_err(), "Queue delivery must not write to live running process");

    hub.send_with_delivery("s-q", "second follow-up", vec![], true, SendDelivery::Queue, None, vec![], false)
        .unwrap();
    assert_eq!(hub.info("s-q").unwrap().queued.len(), 2);

    // mergeAll collapses multiple queued messages into a single entry.
    hub.queue_action("s-q", &json!({ "action": "mergeAll" })).unwrap();
    let info = hub.info("s-q").unwrap();
    assert_eq!(info.queued.len(), 1);
    assert!(info.queued[0].text.contains("first follow-up"));
    assert!(info.queued[0].text.contains("second follow-up"));

    // Explicit Steer action dispatches the queued item immediately into the live process.
    let qid = info.queued[0].id.clone();
    hub.queue_action("s-q", &json!({ "action": "steer", "id": qid })).unwrap();
    assert!(hub.info("s-q").unwrap().queued.is_empty());
    let cmd = rx.try_recv().expect("Steer should dispatch to live adapter channel");
    assert!(matches!(cmd, AdapterCmd::Send { .. }));
}

#[test]
fn rewind_truncates_events_restores_files_and_supports_undo_and_fork() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let run = |a: &[&str]| {
        let st = std::process::Command::new("git")
            .args(a)
            .current_dir(&repo)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .status()
            .unwrap();
        assert!(st.success(), "{a:?}");
    };
    run(&["init", "-q", "-b", "main"]);
    run(&["config", "user.email", "t@t"]);
    run(&["config", "user.name", "t"]);
    run(&["config", "core.autocrlf", "false"]);
    std::fs::write(repo.join("app.txt"), "initial\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "init"]);

    let cwd = repo.to_string_lossy().to_string();
    let hub = Hub::new(Store::open_memory().unwrap(), DaemonSettings::default());
    let _rx = live(&hub, "s-rw", SessionMode::Structured, SessionStatus::Idle, 100);
    {
        let rt = hub.get("s-rw").unwrap();
        let mut info = rt.info.lock().unwrap();
        info.tool = ToolKind::Claude;
        info.cwd = cwd.clone();
    }

    // Turn 1
    hub.emit("s-rw", 0, EventBody::UserMessage { text: "turn one".into(), images: vec![], origin: None });
    let seq1 = hub.info("s-rw").unwrap().last_seq;
    hub.emit("s-rw", 0, EventBody::AssistantText { id: "a1".into(), text: "answer one".into() });

    // Capture base checkpoint for Turn 2
    let base_ref = "refs/yi/checkpoints/s-rw/t2-base";
    crate::gitops::capture_checkpoint(&cwd, base_ref).unwrap();
    hub.emit("s-rw", 0, EventBody::UserMessage { text: "turn two bad edit".into(), images: vec![], origin: None });
    let seq2 = hub.info("s-rw").unwrap().last_seq;
    std::fs::write(repo.join("app.txt"), "broken-by-turn-2\n").unwrap();
    let end_ref = "refs/yi/checkpoints/s-rw/t2-end";
    crate::gitops::capture_checkpoint(&cwd, end_ref).unwrap();
    hub.emit("s-rw", 0, EventBody::AssistantText { id: "a2".into(), text: "answer two".into() });
    hub.emit("s-rw", 0, EventBody::TurnEnd { stop_reason: None, model: None });
    {
        let rt = hub.get("s-rw").unwrap();
        let mut info = rt.info.lock().unwrap();
        info.status = SessionStatus::Idle;
        info.checkpoints.push(TurnCheckpoint {
            turn: 2,
            user_seq: seq2,
            turn_end_seq: None,
            base_ref: base_ref.into(),
            end_ref: Some(end_ref.into()),
            files_changed: 1,
            added: 1,
            deleted: 1,
            paths: vec!["app.txt".into()],
        });
    }

    // Rewind to turn 2 with file restore
    let res = hub.rewind("s-rw", seq2, true).unwrap();
    assert_eq!(res["filesRestored"], true);
    assert_eq!(res["restoredPrompt"]["text"], "turn two bad edit");
    assert_eq!(std::fs::read_to_string(repo.join("app.txt")).unwrap(), "initial\n");
    let undo_ref = res["undoRef"].as_str().unwrap().to_string();
    let after_events = hub.backlog("s-rw", 0).unwrap();
    assert!(after_events.iter().any(|e| e.seq == seq1));
    assert!(!after_events.iter().any(|e| matches!(&e.body, EventBody::UserMessage { text, .. } if text == "turn two bad edit")));
    assert!(after_events.iter().any(|e| matches!(&e.body, EventBody::Rewound { files_restored: true, .. })));

    // Undo file restore brings back turn 2's file state
    let undone = hub.rewind_undo("s-rw", &undo_ref).unwrap();
    assert!(undone["restoredFiles"].as_u64().unwrap_or(0) >= 1);
    assert_eq!(std::fs::read_to_string(repo.join("app.txt")).unwrap(), "broken-by-turn-2\n");
}

#[test]
fn workspace_terminal_survives_chat_session_delete() {
    let hub = Hub::new(Store::open_memory().unwrap(), DaemonSettings::default());
    let _rx_chat = live(&hub, "chat-1", SessionMode::Structured, SessionStatus::Idle, 100);
    let _rx_term = live(&hub, "term-ws", SessionMode::Terminal, SessionStatus::Running, 100);
    {
        let rt = hub.get("term-ws").unwrap();
        let mut info = rt.info.lock().unwrap();
        info.tool = ToolKind::Shell;
        info.parent_id = None;
        info.workspace_dir = Some("/tmp/repo-wt".into());
        info.cwd = "/tmp/repo-wt".into();
    }
    hub.delete("chat-1").unwrap();
    assert!(hub.get("chat-1").is_err());
    assert!(hub.get("term-ws").is_ok(), "workspace-scoped terminal must survive chat deletion");
    let removed = hub.delete_workspace_terminals("/tmp/repo-wt");
    assert_eq!(removed, 1);
    assert!(hub.get("term-ws").is_err());
}

#[test]
fn shared_terminal_does_not_downgrade_ai_checkpoint_and_rewind_handles_file_dir_collision() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo-ckpt");
    std::fs::create_dir_all(&repo).unwrap();
    let run_git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr));
    };
    run_git(&["init"]);
    run_git(&["config", "user.email", "test@example.com"]);
    run_git(&["config", "user.name", "Test"]);
    run_git(&["config", "core.autocrlf", "false"]);
    std::fs::write(repo.join("tracked.txt"), "v1\n").unwrap();
    std::fs::write(repo.join("slot"), "i-am-a-file\n").unwrap();
    run_git(&["add", "."]);
    run_git(&["commit", "-m", "init"]);

    let repo_str = repo.to_str().unwrap().to_string();
    let hub = Hub::new(Store::open_memory().unwrap(), DaemonSettings::default());
    let _rx_ai = live(&hub, "s-ai", SessionMode::Structured, SessionStatus::Running, 100);
    let _rx_ws_term = live(&hub, "s-ws-term", SessionMode::Terminal, SessionStatus::Running, 100);
    {
        let rt_ai = hub.get("s-ai").unwrap();
        let mut info = rt_ai.info.lock().unwrap();
        info.cwd = repo_str.clone();
        info.tool = ToolKind::Claude;
    }
    {
        let rt_t = hub.get("s-ws-term").unwrap();
        let mut info = rt_t.info.lock().unwrap();
        info.cwd = repo_str.clone();
        info.tool = ToolKind::Shell;
        info.workspace_dir = Some(repo_str.clone());
    }
    let key = norm_cwd(&crate::paths::expand(&repo_str).to_string_lossy());
    assert!(
        !hub.has_concurrent_turn_in_cwd("s-ai", &key),
        "workspace-scoped shell terminal must not trigger concurrent-AI partial checkpoint downgrade"
    );

    // Turn 1: pure Q&A (no file changes), turn 2: bash script creates untracked file AND turns `slot` file into a directory.
    let base1_ref = "refs/yi/checkpoints/s-ai/1-base";
    let end1_ref = "refs/yi/checkpoints/s-ai/1-end";
    let base2_ref = "refs/yi/checkpoints/s-ai/2-base";
    let end2_ref = "refs/yi/checkpoints/s-ai/2-end";
    assert!(crate::gitops::capture_checkpoint(&repo_str, base1_ref).unwrap().is_some());
    assert!(crate::gitops::capture_checkpoint(&repo_str, end1_ref).unwrap().is_some());
    assert!(crate::gitops::capture_checkpoint(&repo_str, base2_ref).unwrap().is_some());
    std::fs::write(repo.join("tracked.txt"), "v2-broken\n").unwrap();
    std::fs::write(repo.join("script-created.txt"), "from-bash\n").unwrap();
    std::fs::remove_file(repo.join("slot")).unwrap();
    std::fs::create_dir_all(repo.join("slot")).unwrap();
    std::fs::write(repo.join("slot/nested.txt"), "nested\n").unwrap();
    assert!(crate::gitops::capture_checkpoint(&repo_str, end2_ref).unwrap().is_some());

    hub.emit("s-ai", 0, EventBody::UserMessage { text: "turn 1 question".into(), images: vec![], origin: None });
    hub.emit("s-ai", 0, EventBody::AssistantText { id: "a1".into(), text: "turn 1 answer".into() });
    hub.emit("s-ai", 0, EventBody::UserMessage { text: "turn 2 edit".into(), images: vec![], origin: None });
    hub.emit("s-ai", 0, EventBody::AssistantText { id: "a2".into(), text: "turn 2 done".into() });
    let events = hub.store.events_up_to("s-ai", None, 100).unwrap();
    let u1_seq = events.iter().find(|e| matches!(&e.body, EventBody::UserMessage { text, .. } if text == "turn 1 question")).unwrap().seq;
    let u2_seq = events.iter().find(|e| matches!(&e.body, EventBody::UserMessage { text, .. } if text == "turn 2 edit")).unwrap().seq;

    {
        let rt_ai = hub.get("s-ai").unwrap();
        let mut info = rt_ai.info.lock().unwrap();
        info.status = SessionStatus::Idle;
        info.checkpoints = vec![
            yi_proto::TurnCheckpoint {
                turn: 1,
                user_seq: u1_seq,
                turn_end_seq: Some(u1_seq + 1),
                base_ref: base1_ref.into(),
                end_ref: Some(end1_ref.into()),
                files_changed: 0,
                added: 0,
                deleted: 0,
                paths: vec![],
            },
            yi_proto::TurnCheckpoint {
                turn: 2,
                user_seq: u2_seq,
                turn_end_seq: Some(u2_seq + 1),
                base_ref: base2_ref.into(),
                end_ref: Some(end2_ref.into()),
                files_changed: 3,
                added: 2,
                deleted: 1,
                paths: vec![],
            },
        ];
    }

    // Rewind back to turn 1 (even though turn 1 itself had files_changed == 0, turn 2 edited files!)
    let res = hub.rewind("s-ai", u1_seq, true).unwrap();
    assert_eq!(res["filesRestored"], true);
    let undo_ref = res["undoRef"].as_str().unwrap().to_string();
    assert_eq!(std::fs::read_to_string(repo.join("tracked.txt")).unwrap(), "v1\n");
    assert!(!repo.join("script-created.txt").exists(), "untracked script-created file must be removed on rewind");
    assert!(repo.join("slot").is_file(), "directory colliding with tracked file must be restored back to file");
    assert_eq!(std::fs::read_to_string(repo.join("slot")).unwrap(), "i-am-a-file\n");

    // Undo file restore cleanly brings back turn 2 state including file->dir change
    let undone = hub.rewind_undo("s-ai", &undo_ref).unwrap();
    assert!(undone["restoredFiles"].as_u64().unwrap_or(0) >= 1);
    assert_eq!(std::fs::read_to_string(repo.join("tracked.txt")).unwrap(), "v2-broken\n");
    assert!(repo.join("script-created.txt").exists());
    assert!(repo.join("slot/nested.txt").exists());
}

#[test]
fn truncate_native_jsonl_handles_claude_codex_and_codebuddy_safely() {
    // 1. Claude: skips isSidechain & tool_result-only user messages; rewrites sessionId
    let claude_ok = [
        r#"{"type":"user","sessionId":"old-1","message":{"role":"user","content":"turn 1"}}"#,
        r#"{"type":"assistant","sessionId":"old-1","message":{"role":"assistant","content":[{"type":"tool_use","id":"t1","name":"Bash"}]}}"#,
        r#"{"type":"user","sessionId":"old-1","isSidechain":true,"message":{"role":"user","content":"subagent prompt"}}"#,
        r#"{"type":"user","sessionId":"old-1","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"ok"}]}}"#,
        r#"{"type":"assistant","sessionId":"old-1","message":{"role":"assistant","content":[{"type":"text","text":"done 1"}]}}"#,
        r#"{"type":"user","sessionId":"old-1","message":{"role":"user","content":"turn 2"}}"#,
        r#"{"type":"assistant","sessionId":"old-1","message":{"role":"assistant","content":[{"type":"text","text":"done 2"}]}}"#,
    ]
    .join("\n");
    let trunc = crate::agents::common::jsonl_rewind::truncate_native_jsonl_content(
        crate::agents::common::jsonl_rewind::JsonlRewindFormat::ProjectMessages,
        &claude_ok,
        1,
        "new-1",
    )
        .expect("closed Claude turn 1 should truncate natively");
    assert!(trunc.contains("done 1"));
    assert!(trunc.contains("\"sessionId\":\"new-1\""));
    assert!(!trunc.contains("turn 2"));

    // 2. Claude: unclosed tool_use at truncation boundary must return None (fall back to digest so API never 400s)
    let claude_open_tool = [
        r#"{"type":"user","sessionId":"old-2","message":{"role":"user","content":"turn 1"}}"#,
        r#"{"type":"assistant","sessionId":"old-2","message":{"role":"assistant","content":[{"type":"tool_use","id":"t1","name":"Bash"}]}}"#,
        r#"{"type":"user","sessionId":"old-2","message":{"role":"user","content":"turn 2 interrupting tool"}}"#,
    ]
    .join("\n");
    assert!(
        crate::agents::common::jsonl_rewind::truncate_native_jsonl_content(
            crate::agents::common::jsonl_rewind::JsonlRewindFormat::ProjectMessages,
            &claude_open_tool,
            1,
            "new-2",
        )
        .is_none(),
        "unclosed Claude tool_use must refuse native JSONL truncation"
    );

    // 3. Codex: new `item_completed` UserMessage format strips turn-2 `turn_context` + `response_item(role:user)` prelude
    let codex_new = [
        r#"{"type":"session_meta","payload":{"id":"codex-old","cwd":"/tmp"}}"#,
        r#"{"type":"turn_context","payload":{"turn_id":"1"}}"#,
        r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"turn 1"}]}}"#,
        r#"{"type":"event_msg","payload":{"type":"item_completed","item":{"type":"UserMessage","content":[{"type":"text","text":"turn 1"}]}}}"#,
        r#"{"type":"event_msg","payload":{"type":"agent_message","message":"ans 1"}}"#,
        r#"{"type":"turn_context","payload":{"turn_id":"2"}}"#,
        r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"turn 2"}]}}"#,
        r#"{"type":"event_msg","payload":{"type":"item_completed","item":{"type":"UserMessage","content":[{"type":"text","text":"turn 2"}]}}}"#,
        r#"{"type":"event_msg","payload":{"type":"agent_message","message":"ans 2"}}"#,
    ]
    .join("\n");
    let codex_trunc = crate::agents::common::jsonl_rewind::truncate_native_jsonl_content(
        crate::agents::common::jsonl_rewind::JsonlRewindFormat::RolloutEvents,
        &codex_new,
        1,
        "codex-new",
    )
        .expect("Codex item_completed format should truncate cleanly");
    assert!(codex_trunc.contains("\"id\":\"codex-new\""));
    assert!(codex_trunc.contains("ans 1"));
    assert!(!codex_trunc.contains("turn 2"), "turn-2 response_item prelude must be stripped: {codex_trunc}");
    assert!(!codex_trunc.contains("\"turn_id\":\"2\""));

    // 4. CodeBuddy: `{type:"message", role:"user"}` format
    let cb = [
        r#"{"type":"message","role":"user","content":"cb 1"}"#,
        r#"{"type":"message","role":"assistant","content":"cb ans 1"}"#,
        r#"{"type":"message","role":"user","content":"cb 2"}"#,
        r#"{"type":"message","role":"assistant","content":"cb ans 2"}"#,
    ]
    .join("\n");
    let cb_trunc = crate::agents::common::jsonl_rewind::truncate_native_jsonl_content(
        crate::agents::common::jsonl_rewind::JsonlRewindFormat::FlatMessages,
        &cb,
        1,
        "cb-new",
    )
        .expect("CodeBuddy should truncate cleanly");
    assert!(cb_trunc.contains("cb ans 1"));
    assert!(!cb_trunc.contains("cb 2"));
}

#[test]
fn preflight_worktree_remove_rejects_dirty_and_commit_msg_detects_new() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let wt_root = tmp.path().join("wts");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&wt_root).unwrap();
    let git = |dir: &std::path::Path, args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr));
    };
    git(&repo, &["init"]);
    git(&repo, &["config", "user.email", "t@e.st"]);
    git(&repo, &["config", "user.name", "Test"]);
    std::fs::write(repo.join("a.txt"), "hello\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-m", "init"]);

    let wt_val = crate::gitops::worktree_add(&wt_root, repo.to_str().unwrap(), "feat-preflight", None, None).unwrap();
    let wt_path = wt_val["path"].as_str().unwrap().to_string();
    std::fs::write(std::path::Path::new(&wt_path).join("brand-new.rs"), "fn main() {}\n").unwrap();

    // Commit message generator must classify untracked ("new") files as add, not update
    let msg_val = crate::gitops::generate_commit_msg(&wt_path, None).unwrap();
    assert!(
        msg_val["message"].as_str().unwrap_or("").contains(": add "),
        "expected ': add ' for untracked new file, got {:?}",
        msg_val["message"]
    );

    // Preflight with force=false MUST fail with git.worktreeDirty before callers kill shared terminals
    let err = crate::gitops::preflight_worktree_remove(&wt_root, Some(repo.to_str().unwrap()), &wt_path, false).unwrap_err();
    let ae = err.downcast_ref::<yi_proto::AppError>().expect("AppError");
    assert_eq!(ae.key(), Some("git.worktreeDirty"));

    // Preflight with force=true succeeds and returns the resolved worktree path
    let resolved = crate::gitops::preflight_worktree_remove(&wt_root, Some(repo.to_str().unwrap()), &wt_path, true).unwrap();
    assert!(!resolved.is_empty());
}

fn sample_acp_agent(id: &str, name: &str, enabled: bool) -> yi_proto::AcpAgentConfig {
    yi_proto::AcpAgentConfig {
        id: id.into(),
        name: name.into(),
        enabled,
        command: "nonexistent-acp-cli-binary".into(),
        args: vec!["--acp".into()],
        env: Default::default(),
        color: Some("#2563eb".into()),
        login_hint: None,
        pass_mcp_servers: true,
        auth_method: None,
        bypass_args: vec![],
        bypass_env: Default::default(),
    }
}

#[tokio::test]
async fn generic_acp_rejects_terminal_and_missing_or_disabled_agent() {
    let dir = tempfile::tempdir().unwrap();
    let existing_exe = std::env::current_exe().unwrap().display().to_string();
    let mut copilot = sample_acp_agent("copilot", "GitHub Copilot", true);
    copilot.command = existing_exe;
    let missing_bin = sample_acp_agent("missing_bin", "Missing CLI", true);
    let mut settings = DaemonSettings::default();
    settings.acp_agents = vec![
        copilot,
        missing_bin,
        sample_acp_agent("disabled_agent", "Disabled Agent", false),
    ];
    let hub = Hub::new(crate::store::Store::open(&dir.path().join("t.db")).unwrap(), settings);

    let make = |mode: SessionMode, acp_agent_id: Option<&str>| CreateParams {
        agent: None,
        tool: "acp".into(),
        cwd: dir.path().display().to_string(),
        mode: Some(mode),
        prompt: None,
        pending_prompt: None,
        images: vec![],
        permission_mode: None,
        model: None,
        effort: None,
        model_config: Default::default(),
        command: None,
        resume_id: None,
        handoff_from: None,
        title: None,
        cols: Some(80),
        rows: Some(24),
        parent_id: None,
        workspace_dir: None,
        side_chat: false,
        bot: None,
        computer_use: false,
        browser_use: false,
        client_mcp: vec![],
        inherit_parent_client_mcp: None,
        append_system_prompt: None,
        account_id: None,
        review: None,
        worktree: false,
        worktree_branch: None,
        worktree_base: None,
        browser_profile_id: None,
        browser_clone_from: None,
        browser_profile_name: None,
        browser_color: None,
        browser_url: None,
        browser_persist: None,
        browser_engine: None,
        collab: None,
        ai_dispatched: false,
        acp_agent_id: acp_agent_id.map(str::to_string),
    };

    // 1. Terminal mode is strictly rejected
    let err = hub.create(make(SessionMode::Terminal, Some("copilot"))).unwrap_err();
    assert_eq!(err.downcast_ref::<yi_proto::AppError>().and_then(|e| e.key()), Some("acp.terminalUnsupported"));

    // 2. Missing acp_agent_id is rejected
    let err = hub.create(make(SessionMode::Structured, None)).unwrap_err();
    assert_eq!(err.downcast_ref::<yi_proto::AppError>().and_then(|e| e.key()), Some("acp.agentRequired"));

    // 3. Unknown acp_agent_id is rejected
    let err = hub.create(make(SessionMode::Structured, Some("ghost"))).unwrap_err();
    assert_eq!(err.downcast_ref::<yi_proto::AppError>().and_then(|e| e.key()), Some("acp.agentNotFound"));

    // 4. Disabled acp_agent_id is rejected
    let err = hub.create(make(SessionMode::Structured, Some("disabled_agent"))).unwrap_err();
    assert_eq!(err.downcast_ref::<yi_proto::AppError>().and_then(|e| e.key()), Some("acp.agentDisabled"));

    // 5. Missing command on PATH is rejected with acp.commandNotFound
    let err = hub.create(make(SessionMode::Structured, Some("missing_bin"))).unwrap_err();
    assert_eq!(err.downcast_ref::<yi_proto::AppError>().and_then(|e| e.key()), Some("acp.commandNotFound"));

    // 6. Creating an enabled agent session succeeds in structured mode, and set_mode(Terminal) is rejected
    let info = hub.create(make(SessionMode::Structured, Some("copilot"))).unwrap();
    assert_eq!(info.tool, ToolKind::Acp);
    assert_eq!(info.acp_agent_id.as_deref(), Some("copilot"));
    assert_eq!(info.acp_agent_name.as_deref(), Some("GitHub Copilot"));
    let err = hub.set_mode(&info.id, SessionMode::Terminal).await.unwrap_err();
    assert_eq!(err.downcast_ref::<yi_proto::AppError>().and_then(|e| e.key()), Some("acp.terminalUnsupported"));
}

#[test]
fn generic_acp_models_isolation_no_bare_fallback_and_scoped_refresh() {
    let dir = tempfile::tempdir().unwrap();
    let hub = Hub::new(crate::store::Store::open(&dir.path().join("t.db")).unwrap(), DaemonSettings::default());
    let opt = |id: &str| ModelOption {
        id: id.into(),
        name: id.into(),
        description: String::new(),
        resolved: String::new(),
        efforts: vec![],
        default_effort: String::new(),
    };

    // Put a bare "acp" entry and an "acp#copilot" entry; "kimi" must NEVER inherit bare "acp"
    hub.remember_models_for(ToolKind::Acp, None, &[opt("bare-should-never-leak")]);
    hub.remember_models_for(ToolKind::Acp, Some("copilot"), &[opt("gpt-5")]);
    assert_eq!(hub.saved_or_fallback(ToolKind::Acp, Some("copilot")).len(), 1);
    assert_eq!(hub.saved_or_fallback(ToolKind::Acp, Some("copilot"))[0].id, "gpt-5");
    assert!(
        hub.saved_or_fallback(ToolKind::Acp, Some("kimi")).is_empty(),
        "ToolKind::Acp must never fall back to bare 'acp' model list"
    );

    // Refresh broadcast only updates sessions with the matching acp_agent_id
    let _rx_a = live(&hub, "s-copilot", SessionMode::Structured, SessionStatus::Idle, 1);
    let _rx_b = live(&hub, "s-kimi", SessionMode::Structured, SessionStatus::Idle, 2);
    {
        let rt_a = hub.get("s-copilot").unwrap();
        let mut info = rt_a.info.lock().unwrap();
        info.tool = ToolKind::Acp;
        info.acp_agent_id = Some("copilot".into());
    }
    {
        let rt_b = hub.get("s-kimi").unwrap();
        let mut info = rt_b.info.lock().unwrap();
        info.tool = ToolKind::Acp;
        info.acp_agent_id = Some("kimi".into());
    }
    hub.apply_refreshed_models(ToolKind::Acp, Some("copilot"), &[opt("gpt-5"), opt("claude-sonnet")]);
    assert_eq!(hub.models_for(&hub.get("s-copilot").unwrap()).len(), 2);
    assert!(hub.models_for(&hub.get("s-kimi").unwrap()).is_empty(), "refresh for copilot must not touch kimi session");
}

#[test]
fn generic_acp_external_ids_and_usage_bucketing_are_isolated() {
    let dir = tempfile::tempdir().unwrap();
    let mut settings = DaemonSettings::default();
    settings.acp_agents = vec![
        sample_acp_agent("copilot", "GitHub Copilot", true),
        sample_acp_agent("kimi", "Kimi Code", true),
    ];
    let hub = Hub::new(crate::store::Store::open(&dir.path().join("t.db")).unwrap(), settings);

    let _rx1 = live(&hub, "s1", SessionMode::Structured, SessionStatus::Idle, 10);
    let _rx2 = live(&hub, "s2", SessionMode::Structured, SessionStatus::Idle, 20);
    for (sid, aid, aname) in [("s1", "copilot", "GitHub Copilot"), ("s2", "kimi", "Kimi Code")] {
        let rt = hub.get(sid).unwrap();
        let mut info = rt.info.lock().unwrap();
        info.tool = ToolKind::Acp;
        info.acp_agent_id = Some(aid.into());
        info.acp_agent_name = Some(aname.into());
        info.external_id = Some("shared-ext-42".into());
        info.model = Some(format!("{aid}-model"));
        hub.store.save_session(&info).unwrap();
    }

    // Imported external IDs are keyed by (agent_key, external_id), so same external_id never collides
    let imported = hub.imported_external_ids();
    assert_eq!(imported.get(&("acp:copilot".into(), "shared-ext-42".into())).map(String::as_str), Some("s1"));
    assert_eq!(imported.get(&("acp:kimi".into(), "shared-ext-42".into())).map(String::as_str), Some("s2"));

    // Usage log records distinct `acp:<agent_id>` buckets per custom agent
    let em1 = Emitter { hub: hub.clone(), sid: "s1".into(), gen: 0 };
    let em2 = Emitter { hub: hub.clone(), sid: "s2".into(), gen: 0 };
    em1.event(EventBody::Usage {
        usage: yi_proto::Usage {
            input_tokens: 1000,
            output_tokens: 200,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            cost_usd: 0.05,
            credits: 0.0,
        },
    });
    em2.event(EventBody::Usage {
        usage: yi_proto::Usage {
            input_tokens: 3000,
            output_tokens: 500,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            cost_usd: 0.15,
            credits: 0.0,
        },
    });

    let rows = hub.store.usage_rows_range(0, None).unwrap();
    let copilot_row = rows.iter().find(|r| r.tool == "acp:copilot").expect("expected acp:copilot usage_log row");
    let kimi_row = rows.iter().find(|r| r.tool == "acp:kimi").expect("expected acp:kimi usage_log row");
    assert_eq!(copilot_row.usage.input_tokens, 1000);
    assert_eq!(kimi_row.usage.input_tokens, 3000);
}

#[tokio::test]
async fn generic_acp_history_import_rejected_and_console_session_actions_consistent() {
    let dir = tempfile::tempdir().unwrap();
    let mut settings = DaemonSettings::default();
    settings.acp_agents = vec![
        sample_acp_agent("copilot", "GitHub Copilot", true),
        sample_acp_agent("kimi", "Kimi Code", true),
        sample_acp_agent("disabled_agent", "Disabled Agent", false),
    ];
    let hub = Hub::new(crate::store::Store::open(&dir.path().join("t.db")).unwrap(), settings.clone());

    // 1. Hub::import_history must reject ToolKind::Acp without creating a broken SQLite session.
    let resp = hub
        .import_history(
            vec![HistoryImportItem {
                agent: None,
                tool: ToolKind::Acp,
                id: "ext-acp-1".into(),
                cwd: dir.path().display().to_string(),
                title: Some("Broken".into()),
                updated_at: None,
                mode: Some(SessionMode::Structured),
                account_id: None,
            }],
            false,
        )
        .await;
    assert_eq!(resp.imported, 0);
    assert_eq!(resp.failed, 1);
    assert_eq!(
        resp.results[0].error_detail.as_ref().map(|d| d.key.as_str()),
        Some("history.toolUnsupported")
    );
    assert!(hub.list().is_empty(), "rejected ToolKind::Acp import must not persist any session");

    // 2. Console MCP `session` domain schema, validate_confirm, and session.list consistency.
    let _rx_c = live(&hub, "s-copilot", SessionMode::Structured, SessionStatus::Idle, 10);
    let _rx_k = live(&hub, "s-kimi", SessionMode::Structured, SessionStatus::Idle, 20);
    let _rx_cl = live(&hub, "s-claude", SessionMode::Structured, SessionStatus::Idle, 30);
    for (sid, tool, aid, aname) in [
        ("s-copilot", ToolKind::Acp, Some("copilot"), Some("GitHub Copilot")),
        ("s-kimi", ToolKind::Acp, Some("kimi"), Some("Kimi Code")),
        ("s-claude", ToolKind::Claude, None, None),
    ] {
        let rt = hub.get(sid).unwrap();
        let mut info = rt.info.lock().unwrap();
        info.tool = tool;
        info.acp_agent_id = aid.map(str::to_string);
        info.acp_agent_name = aname.map(str::to_string);
        info.cwd = dir.path().display().to_string();
        hub.store.save_session(&info).unwrap();
    }
    let caller = crate::capabilities::CallerContext::from_session(
        hub.info("s-copilot").unwrap(),
        dir.path().to_path_buf(),
        false,
        "test".into(),
    );
    let action = |name: &str| {
        crate::console_mcp::domains::session::ACTIONS
            .iter()
            .find(|a| a.name == name)
            .unwrap()
    };

    // session.create validates acpAgentId before confirmation
    let create_act = action("create");
    let cwd_str = dir.path().display().to_string();
    assert!(crate::console_mcp::domains::session::validate_confirm(
        &hub,
        &caller,
        create_act,
        &json!({"tool": "acp", "cwd": cwd_str})
    )
    .is_err());
    assert!(crate::console_mcp::domains::session::validate_confirm(
        &hub,
        &caller,
        create_act,
        &json!({"tool": "acp", "acpAgentId": "ghost", "cwd": cwd_str})
    )
    .is_err());
    assert!(crate::console_mcp::domains::session::validate_confirm(
        &hub,
        &caller,
        create_act,
        &json!({"tool": "acp", "acpAgentId": "disabled_agent", "cwd": cwd_str})
    )
    .is_err());
    assert!(crate::console_mcp::domains::session::validate_confirm(
        &hub,
        &caller,
        create_act,
        &json!({"tool": "acp", "acpAgentId": "kimi", "cwd": cwd_str})
    )
    .is_ok());

    // session.handoff allows handing off between two distinct enabled custom ACP agents, rejects same/missing/disabled
    let handoff_act = action("handoff");
    assert!(crate::console_mcp::domains::session::validate_confirm(
        &hub,
        &caller,
        handoff_act,
        &json!({"tool": "acp", "acpAgentId": "copilot"})
    )
    .is_err());
    assert!(crate::console_mcp::domains::session::validate_confirm(
        &hub,
        &caller,
        handoff_act,
        &json!({"tool": "acp"})
    )
    .is_err());
    assert!(crate::console_mcp::domains::session::validate_confirm(
        &hub,
        &caller,
        handoff_act,
        &json!({"tool": "acp", "acpAgentId": "disabled_agent"})
    )
    .is_err());
    assert!(crate::console_mcp::domains::session::validate_confirm(
        &hub,
        &caller,
        handoff_act,
        &json!({"tool": "acp", "acpAgentId": "kimi"})
    )
    .is_ok());

    // session.history_import rejects ToolKind::Acp in validate_confirm
    let import_act = action("history_import");
    assert!(crate::console_mcp::domains::session::validate_confirm(
        &hub,
        &caller,
        import_act,
        &json!({"tool": "acp", "id": "ext-1"})
    )
    .is_err());

    // [ri2-2] `agent`-only payloads validate and summarize identically to legacy `tool`/`acpAgentId`,
    // and conflicting `agent`/`tool`/`acpAgentId` fields are rejected across create, handoff, and history_import.
    assert!(crate::console_mcp::domains::session::validate_confirm(
        &hub,
        &caller,
        create_act,
        &json!({"agent": "acp:kimi", "cwd": cwd_str})
    )
    .is_ok());
    assert!(crate::console_mcp::domains::session::validate_confirm(
        &hub,
        &caller,
        create_act,
        &json!({"agent": "codex", "tool": "claude", "cwd": cwd_str})
    )
    .is_err());
    assert!(crate::console_mcp::domains::session::validate_confirm(
        &hub,
        &caller,
        create_act,
        &json!({"agent": "acp:kimi", "acpAgentId": "copilot", "cwd": cwd_str})
    )
    .is_err());
    assert!(crate::console_mcp::domains::session::validate_confirm(
        &hub,
        &caller,
        create_act,
        &json!({"agent": "codex", "acpAgentId": "kimi", "cwd": cwd_str})
    )
    .is_err());
    assert!(crate::console_mcp::domains::session::validate_confirm(
        &hub,
        &caller,
        handoff_act,
        &json!({"agent": "acp:kimi"})
    )
    .is_ok());
    assert!(crate::console_mcp::domains::session::validate_confirm(
        &hub,
        &caller,
        handoff_act,
        &json!({"agent": "codex", "tool": "claude"})
    )
    .is_err());
    assert!(crate::console_mcp::domains::session::validate_confirm(
        &hub,
        &caller,
        import_act,
        &json!({"agent": "claude", "id": "ext-2"})
    )
    .is_ok());
    assert!(crate::console_mcp::domains::session::validate_confirm(
        &hub,
        &caller,
        import_act,
        &json!({"agent": "claude", "tool": "codex", "id": "ext-2"})
    )
    .is_err());
    let sum_create = crate::console_mcp::domains::session::summarize_confirm(
        "create",
        &json!({"agent": "acp:kimi", "cwd": cwd_str}),
    )
    .unwrap();
    assert!(
        sum_create.contains("Create acp:kimi session in "),
        "unexpected create summary: {sum_create}"
    );
    let sum_handoff = crate::console_mcp::domains::session::summarize_confirm(
        "handoff",
        &json!({"agent": "codex"}),
    )
    .unwrap();
    assert_eq!(sum_handoff, "Hand off current session to codex");
    let sum_import = crate::console_mcp::domains::session::summarize_confirm(
        "history_import",
        &json!({"agent": "claude", "id": "ext-2"}),
    )
    .unwrap();
    assert_eq!(sum_import, "Import external claude session ext-2");

    // history_list schema omits acpAgentId; list schema includes acpAgentId
    let history_list_schema = (action("history_list").input_schema)();
    assert!(history_list_schema["properties"].get("acpAgentId").is_none());
    let list_act = action("list");
    let list_schema = (list_act.input_schema)();
    assert!(list_schema["properties"].get("acpAgentId").is_some());

    // session.list filters by acpAgentId and returns acpAgentId + acpAgentName
    let cancel = crate::capabilities::CancelToken::new();
    let ctx = crate::console_mcp::domains::CallCtx {
        hub: &hub,
        caller: &caller,
        cwd: dir.path(),
        readonly_memory: false,
        settings: &settings,
        cancel: &cancel,
    };
    let filtered = crate::console_mcp::domains::session::call(
        &ctx,
        list_act,
        json!({"acpAgentId": "kimi"}),
    )
    .await;
    let rows = filtered["structuredContent"]["sessions"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["sessionId"], "s-kimi");
    assert_eq!(rows[0]["acpAgentId"], "kimi");
    assert_eq!(rows[0]["acpAgentName"], "Kimi Code");

    let all = crate::console_mcp::domains::session::call(&ctx, list_act, json!({})).await;
    let all_rows = all["structuredContent"]["sessions"].as_array().unwrap();
    assert_eq!(all_rows.len(), 3);
    let copilot_row = all_rows.iter().find(|r| r["sessionId"] == "s-copilot").unwrap();
    assert_eq!(copilot_row["acpAgentId"], "copilot");
    assert_eq!(copilot_row["acpAgentName"], "GitHub Copilot");
}

#[tokio::test]
async fn delete_browser_session_preserves_profile_when_referenced_by_ai_or_panel_view() {
    let tmp = tempfile::tempdir().unwrap();
    let _ = crate::paths::ensure_test_home();
    let mut settings = DaemonSettings::default();
    let fake_exe = tmp.path().join(if cfg!(windows) { "chrome.exe" } else { "chrome" });
    std::fs::write(&fake_exe, b"").unwrap();
    settings.browser.executable_path = Some(fake_exe.to_string_lossy().into_owned());

    let hub = Hub::new(Store::open_memory().unwrap(), settings.clone());
    let created = hub
        .create_browser_profile(&json!({
            "name": "Shared Team",
            "color": "blue",
            "isDefault": true,
        }))
        .unwrap();
    let pid = created.profile.id.clone();

    let insert_browser_session = |sid: &str| {
        std::fs::create_dir_all(crate::browser::container_dir(&pid)).unwrap();
        let _rx = live(&hub, sid, SessionMode::Structured, SessionStatus::Idle, 1);
        let rt = hub.get(sid).unwrap();
        {
            let mut g = rt.info.lock().unwrap();
            g.tool = ToolKind::Browser;
            g.browser = Some(yi_proto::BrowserSessionMeta {
                profile_id: pid.clone(),
                profile_name: "Shared Team".into(),
                color: "blue".into(),
                persist: true,
                engine: yi_proto::BrowserEngine::Cdp,
                tabs: vec![],
                active_tab: None,
            });
        }
        hub.store.save_session(&hub.info(sid).unwrap()).unwrap();
    };

    // 1. Referenced by an AI session (`browser_profile_id`): deleting Browser session with delete_profile=true keeps container
    insert_browser_session("bs-ref-ai");
    let _rx_ai = live(&hub, "ai-bound", SessionMode::Structured, SessionStatus::Idle, 1);
    hub.get("ai-bound").unwrap().info.lock().unwrap().browser_profile_id = Some(pid.clone());
    hub.store.save_session(&hub.info("ai-bound").unwrap()).unwrap();

    hub.prepare_session_delete("bs-ref-ai", true).await;
    hub.delete_with_opts("bs-ref-ai", true).unwrap();
    assert!(
        hub.store.get_browser_profile(&pid).unwrap().is_some(),
        "profile referenced by AI session must remain in DB"
    );
    assert!(
        crate::browser::container_dir(&pid).exists(),
        "profile dir referenced by AI session must remain on disk"
    );

    // 2. Unbind AI session, bind a File Panel CDP view (`fpweb-*`): deleting Browser session still preserves container
    hub.get("ai-bound").unwrap().info.lock().unwrap().browser_profile_id = None;
    hub.store.save_session(&hub.info("ai-bound").unwrap()).unwrap();
    hub.browsers
        .configure_with_profile("fpweb-panel-1", Some(&pid), &settings)
        .unwrap();
    insert_browser_session("bs-ref-panel");

    hub.prepare_session_delete("bs-ref-panel", true).await;
    hub.delete_with_opts("bs-ref-panel", true).unwrap();
    assert!(
        hub.store.get_browser_profile(&pid).unwrap().is_some(),
        "profile referenced by active File Panel CDP view must remain in DB"
    );
    assert!(
        crate::browser::container_dir(&pid).exists(),
        "profile dir referenced by File Panel CDP view must remain on disk"
    );

    // 3. Release File Panel CDP view: deleting the last Browser session with delete_profile=true removes DB row and dir
    hub.browsers.change("fpweb-panel-1", "stop").unwrap();
    insert_browser_session("bs-unreferenced");

    hub.prepare_session_delete("bs-unreferenced", true).await;
    let dir_before = crate::browser::container_dir(&pid);
    std::fs::create_dir_all(&dir_before).unwrap();
    hub.delete_with_opts("bs-unreferenced", true).unwrap();
    assert!(
        hub.store.get_browser_profile(&pid).unwrap().is_none(),
        "unreferenced profile must be deleted when delete_profile=true"
    );
    assert!(
        !dir_before.exists(),
        "unreferenced profile dir must be removed from disk"
    );
}

#[tokio::test]
async fn browser_session_copilot_syncs_profile_id_without_double_counting_consumers() {
    let dir = tempfile::tempdir().unwrap();
    let _ = crate::paths::ensure_test_home();
    let fake_chrome = dir.path().join(if cfg!(windows) { "chrome.exe" } else { "chrome" });
    std::fs::write(&fake_chrome, b"").unwrap();
    let fake_claude = dir.path().join("claude");
    std::fs::write(&fake_claude, b"").unwrap();

    let mut settings = DaemonSettings::default();
    settings.browser.executable_path = Some(fake_chrome.to_string_lossy().into_owned());
    settings.tools.insert(
        "claude".into(),
        yi_proto::ToolOverride {
            command: fake_claude.display().to_string(),
            ..Default::default()
        },
    );
    let hub = Hub::new(Store::open_memory().unwrap(), settings);

    let p1 = hub
        .create_browser_profile(&json!({ "name": "Profile One", "color": "blue" }))
        .unwrap()
        .profile
        .id;
    let p2 = hub
        .create_browser_profile(&json!({ "name": "Profile Two", "color": "green" }))
        .unwrap()
        .profile
        .id;

    let s1 = hub
        .create(CreateParams {
            tool: "browser".into(),
            cwd: dir.path().display().to_string(),
            browser_profile_id: Some(p1.clone()),
            browser_engine: Some(BrowserEngine::Cdp),
            ..Default::default()
        })
        .unwrap();

    let copilot = hub
        .create(CreateParams {
            tool: "claude".into(),
            cwd: dir.path().display().to_string(),
            parent_id: Some(s1.id.clone()),
            side_chat: true,
            browser_use: true,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(copilot.browser_profile_id.as_deref(), Some(p1.as_str()));

    // Opening an Ask AI Copilot side chat must NOT double-count P1's session_count (remains 1, not 2)
    let count_of = |pid: &str| -> u32 {
        hub.list_browser_profiles()
            .unwrap()
            .into_iter()
            .find(|v| v.profile.id == pid)
            .map(|v| v.session_count)
            .unwrap_or(0)
    };
    assert_eq!(count_of(&p1), 1, "Browser session + its Copilot side chat must count as 1 consumer");
    assert_eq!(count_of(&p2), 0);

    // Deleting P1 while in use reports count=1 (not 2)
    let err = hub.delete_browser_profile(&p1, false).await.unwrap_err();
    assert!(err.to_string().contains("1 browser session"), "expected count=1, got: {err}");

    // Switching parent Browser session from P1 -> P2 updates Copilot's `browser_profile_id` to P2 and drops P1 count to 0
    hub.update_browser_session(&s1.id, &json!({ "profileId": p2 }))
        .await
        .unwrap();
    let copilot_after_switch = hub.info(&copilot.id).unwrap();
    assert!(copilot_after_switch.browser_use);
    assert_eq!(copilot_after_switch.browser_profile_id.as_deref(), Some(p2.as_str()));
    assert_eq!(count_of(&p1), 0, "P1 must have 0 consumers after parent Browser session switched to P2");
    assert_eq!(count_of(&p2), 1);

    // Deleting old profile P1 without force now succeeds cleanly (no stale 409 Conflict from Copilot)
    hub.delete_browser_profile(&p1, false).await.unwrap();
    assert!(hub.store.get_browser_profile(&p1).unwrap().is_none());

    // Switching parent Browser session to Native clears both `browser_use` and `browser_profile_id` on Copilot
    hub.update_browser_session(&s1.id, &json!({ "engine": "native" }))
        .await
        .unwrap();
    let copilot_native = hub.info(&copilot.id).unwrap();
    assert!(!copilot_native.browser_use);
    assert!(copilot_native.browser_profile_id.is_none());
    assert_eq!(count_of(&p2), 1);

    hub.delete_browser_profile(&p2, true).await.unwrap();
}

/// Strip `#[cfg(test)]` annotated items (such as `#[cfg(test)] mod tests;` and test-only helper
/// methods) while keeping 100% of production code in the file for static invariant scanning.
fn strip_cfg_test_items(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    let mut lines = src.lines().peekable();
    while let Some(line) = lines.next() {
        let trimmed = line.trim();
        if trimmed == "#[cfg(test)]" {
            // Skip any stacked attributes (e.g. `#[allow(...)]`) on the test-only item.
            while let Some(next) = lines.peek() {
                let nt = next.trim();
                if nt.is_empty() || nt.starts_with("#[") || nt.starts_with("//") {
                    out.push('\n');
                    lines.next();
                } else {
                    break;
                }
            }
            // Skip the item body: either a semicolon-terminated declaration (`mod tests;`, struct field)
            // or a brace-delimited block (`fn ... { ... }`, `mod tests { ... }`).
            let mut depth: i32 = 0;
            let mut saw_brace = false;
            out.push('\n');
            for body_line in lines.by_ref() {
                out.push('\n');
                let code = body_line.split("//").next().unwrap_or("");
                for ch in code.chars() {
                    if ch == '{' {
                        depth += 1;
                        saw_brace = true;
                    } else if ch == '}' {
                        depth -= 1;
                    }
                }
                if saw_brace {
                    if depth <= 0 {
                        break;
                    }
                } else {
                    let bt = code.trim();
                    if bt.ends_with(';') || bt.ends_with(',') {
                        break;
                    }
                }
            }
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Static architecture invariant guard: non-test `hub/` source files must never branch on or import concrete AI agents.
#[test]
fn sidebar_order_persists_scopes_enforces_rev_and_preserves_pinned_slots() {
    let dir = tempfile::tempdir().unwrap();
    let accounts = Arc::new(crate::accounts::test_manager(dir.path().join("base"), dir.path().join("home")));
    let hub = Hub::with_accounts(Store::open_memory().unwrap(), DaemonSettings::default(), accounts);
    let mut bus = hub.bus.subscribe();

    // Seed three sessions in /repo/a, one in a Windows path with non-ASCII uppercase letters, one browser session, and one side chat.
    let _rx1 = live(&hub, "s1", SessionMode::Structured, SessionStatus::Idle, 100);
    let _rx2 = live(&hub, "s2", SessionMode::Structured, SessionStatus::Idle, 200);
    let _rx3 = live(&hub, "s3", SessionMode::Structured, SessionStatus::Idle, 300);
    let _rx4 = live(&hub, "sb1", SessionMode::Structured, SessionStatus::Idle, 400);
    let _rx5 = live(&hub, "web1", SessionMode::Structured, SessionStatus::Idle, 500);
    let _rx6 = live(&hub, "side1", SessionMode::Structured, SessionStatus::Idle, 600);
    for (id, cwd, tool, side_parent) in [
        ("s1", "/repo/a", ToolKind::Kiro, None),
        ("s2", "/repo/a/", ToolKind::Kiro, None),
        ("s3", "/repo/a", ToolKind::Kiro, None),
        ("sb1", r"C:\Work\Café\Übung\", ToolKind::Kiro, None),
        ("web1", "/repo/a", ToolKind::Browser, None),
        ("side1", "/repo/a", ToolKind::Kiro, Some("s1")),
    ] {
        let rt = hub.get(id).unwrap();
        let mut info = rt.info.lock().unwrap();
        info.cwd = cwd.into();
        info.tool = tool;
        if let Some(pid) = side_parent {
            info.parent_id = Some(pid.into());
            info.side_chat = true;
        }
        hub.store.save_session(&info).unwrap();
    }

    let initial = hub.get_sidebar_order().unwrap();
    assert_eq!(initial, SidebarOrder::default());

    // Set directory order using full Unicode lowercase (matching JS `toLowerCase()`): non-ASCII uppercase Windows path must match `live_dirs` without being pruned.
    let o1 = hub
        .set_sidebar_order(SidebarOrderSetParams {
            scope: SidebarOrderScope::Dirs,
            dir: None,
            ids: Some(vec!["c:/work/café/übung".into(), "/repo/a/".into(), "/repo/missing".into()]),
            order: None,
            reset: false,
            expected_rev: Some(0),
        })
        .unwrap();
    assert_eq!(o1.rev, 1);
    assert_eq!(o1.dirs, vec!["c:/work/café/übung", "/repo/a"]);

    // Stale expected_rev must be rejected with CONFLICT without mutating stored state.
    let conflict = hub
        .set_sidebar_order(SidebarOrderSetParams {
            scope: SidebarOrderScope::Dir,
            dir: Some("/repo/a".into()),
            ids: Some(vec!["s3".into(), "s1".into(), "s2".into()]),
            order: None,
            reset: false,
            expected_rev: Some(0),
        })
        .unwrap_err();
    let app_err = conflict.downcast_ref::<AppError>().expect("expected AppError");
    assert_eq!(app_err.code, error_codes::CONFLICT);
    assert_eq!(app_err.detail.as_ref().map(|d| d.key.as_str()), Some("sidebar.orderConflict"));

    // Save /repo/a order with matching rev.
    let o2 = hub
        .set_sidebar_order(SidebarOrderSetParams {
            scope: SidebarOrderScope::Dir,
            dir: Some("/repo/a/".into()),
            ids: Some(vec!["s3".into(), "s1".into(), "s2".into(), "side1".into(), "deleted-id".into()]),
            order: None,
            reset: false,
            expected_rev: Some(1),
        })
        .unwrap();
    assert_eq!(o2.rev, 2);
    assert_eq!(o2.groups.get("/repo/a"), Some(&vec!["s3".into(), "s1".into(), "s2".into()]));

    // Pin s1 and s2, reorder pinned, and verify s1/s2 remain in groups["/repo/a"]!
    hub.pin("s1", true).unwrap();
    hub.pin("s2", true).unwrap();
    let o3 = hub
        .set_sidebar_order(SidebarOrderSetParams {
            scope: SidebarOrderScope::Pinned,
            dir: None,
            ids: Some(vec!["s2".into(), "s1".into(), "s3".into()]),
            order: None,
            reset: false,
            expected_rev: Some(2),
        })
        .unwrap();
    assert_eq!(o3.rev, 3);
    assert_eq!(o3.pinned, vec!["s2", "s1"]);
    assert_eq!(
        o3.groups.get("/repo/a"),
        Some(&vec!["s3".into(), "s1".into(), "s2".into()]),
        "pinned sessions must keep their original directory slots"
    );

    // Unpinning s1 removes s1 from order.pinned (so re-pinning lands at top) while preserving groups["/repo/a"].
    hub.pin("s1", false).unwrap();
    let after_unpin = hub.get_sidebar_order().unwrap();
    assert_eq!(after_unpin.rev, 4);
    assert_eq!(after_unpin.pinned, vec!["s2"]);
    assert_eq!(after_unpin.groups.get("/repo/a"), Some(&vec!["s3".into(), "s1".into(), "s2".into()]));

    // Resetting single directory only clears that directory, preserving dirs & pinned.
    let o5 = hub
        .set_sidebar_order(SidebarOrderSetParams {
            scope: SidebarOrderScope::Dir,
            dir: Some("/repo/a".into()),
            ids: None,
            order: None,
            reset: true,
            expected_rev: Some(4),
        })
        .unwrap();
    assert_eq!(o5.rev, 5);
    assert!(!o5.groups.contains_key("/repo/a"));
    assert_eq!(o5.dirs, vec!["c:/work/café/übung", "/repo/a"]);
    assert_eq!(o5.pinned, vec!["s2"]);

    // Saving per-dir session order for a non-ASCII uppercase Windows path must preserve the normalized key.
    let o5b = hub
        .set_sidebar_order(SidebarOrderSetParams {
            scope: SidebarOrderScope::Dir,
            dir: Some("c:/work/café/übung".into()),
            ids: Some(vec!["sb1".into()]),
            order: None,
            reset: false,
            expected_rev: Some(5),
        })
        .unwrap();
    assert_eq!(o5b.rev, 6);
    assert_eq!(o5b.groups.get("c:/work/café/übung"), Some(&vec!["sb1".into()]));

    // Flat scope retains live host sessions (including pinned) and prunes side chats / deleted IDs.
    let o5c = hub
        .set_sidebar_order(SidebarOrderSetParams {
            scope: SidebarOrderScope::Flat,
            dir: None,
            ids: Some(vec!["sb1".into(), "s2".into(), "s1".into(), "side1".into(), "gone".into()]),
            order: None,
            reset: false,
            expected_rev: Some(6),
        })
        .unwrap();
    assert_eq!(o5c.rev, 7);
    assert_eq!(o5c.flat, vec!["sb1", "s2", "s1"]);

    // Verify broadcast events were emitted.
    let mut saw_order_broadcast = 0usize;
    while let Ok(ev) = bus.try_recv() {
        if ev.method == methods::EV_SIDEBAR_ORDER_UPDATED {
            saw_order_broadcast += 1;
        }
    }
    assert!(saw_order_broadcast >= 5, "expected EV_SIDEBAR_ORDER_UPDATED broadcasts, saw {saw_order_broadcast}");

    // Reset all clears everything and bumps rev.
    let o6 = hub
        .set_sidebar_order(SidebarOrderSetParams {
            scope: SidebarOrderScope::All,
            dir: None,
            ids: None,
            order: None,
            reset: true,
            expected_rev: Some(7),
        })
        .unwrap();
    assert_eq!(o6.rev, 8);
    assert!(o6.pinned.is_empty() && o6.dirs.is_empty() && o6.browsers.is_empty() && o6.flat.is_empty() && o6.groups.is_empty());
}

#[test]
fn ai_dispatched_and_bot_task_suppress_turn_end_notify_but_keep_permission_and_async_question() {
    let hub = Hub::new(Store::open_memory().unwrap(), DaemonSettings::default());
    let _rx_ai = live(&hub, "s-ai", SessionMode::Structured, SessionStatus::Running, 100);
    let _rx_collab = live(&hub, "s-collab", SessionMode::Structured, SessionStatus::Running, 100);
    let _rx_task = live(&hub, "s-task", SessionMode::Structured, SessionStatus::Running, 100);
    let _rx_bot = live(&hub, "s-bot", SessionMode::Structured, SessionStatus::Running, 100);
    let _rx_human = live(&hub, "s-human", SessionMode::Structured, SessionStatus::Running, 100);

    {
        let rt = hub.get("s-ai").unwrap();
        let mut info = rt.info.lock().unwrap();
        info.ai_dispatched = true;
        info.title = "AI task".into();
        info.turn = Some(TurnInfo {
            started_at: 100,
            ended_at: None,
            activity: None,
            files_changed: 0,
            rejected: None,
        });
        hub.store.save_session(&info).unwrap();
    }
    {
        // Pre-upgrade collab worker: ai_dispatched == false, collab == Some
        let rt = hub.get("s-collab").unwrap();
        let mut info = rt.info.lock().unwrap();
        info.collab = Some(yi_proto::CollabWorkerMeta {
            run_id: "r1".into(),
            task_id: "t1".into(),
            attempt_id: "a1".into(),
            attempt_no: 1,
            coordinator_principal_id: "sess:main".into(),
            read_only: false,
            read_scope: yi_proto::CollabReadScope::None,
            snapshot_commit: None,
        });
        info.turn = Some(TurnInfo {
            started_at: 100,
            ended_at: None,
            activity: None,
            files_changed: 0,
            rejected: None,
        });
        hub.store.save_session(&info).unwrap();
    }
    {
        let rt = hub.get("s-task").unwrap();
        let mut info = rt.info.lock().unwrap();
        info.bot = Some(BotLink {
            bot_id: "b1".into(),
            bot_name: "Bot".into(),
            role: "task".into(),
            task_id: Some("tk-1".into()),
            client_id: String::new(),
        });
        info.turn = Some(TurnInfo {
            started_at: 100,
            ended_at: None,
            activity: None,
            files_changed: 0,
            rejected: None,
        });
        hub.store.save_session(&info).unwrap();
    }
    {
        let rt = hub.get("s-bot").unwrap();
        let mut info = rt.info.lock().unwrap();
        info.bot = Some(BotLink {
            bot_id: "b1".into(),
            bot_name: "Bot".into(),
            role: "bot".into(),
            task_id: None,
            client_id: String::new(),
        });
        info.turn = Some(TurnInfo {
            started_at: 100,
            ended_at: None,
            activity: None,
            files_changed: 0,
            rejected: None,
        });
        hub.store.save_session(&info).unwrap();
    }
    {
        let rt = hub.get("s-human").unwrap();
        let mut info = rt.info.lock().unwrap();
        info.turn = Some(TurnInfo {
            started_at: 100,
            ended_at: None,
            activity: None,
            files_changed: 0,
            rejected: None,
        });
        hub.store.save_session(&info).unwrap();
    }

    let drain_notifies = |rx: &mut broadcast::Receiver<Arc<Outbound>>| -> Vec<Value> {
        let mut out = vec![];
        while let Ok(msg) = rx.try_recv() {
            if msg.method == methods::EV_NOTIFY {
                out.push(msg.params.clone());
            }
        }
        out
    };

    // 1) 2A invariant: PermissionRequest and AsyncQuestion ALWAYS emit EV_NOTIFY(kind="permission")
    //    for ai_dispatched, legacy collab, and bot.role == "task".
    let mut bus = hub.bus.subscribe();
    for sid in ["s-ai", "s-collab", "s-task"] {
        hub.emit(
            sid,
            0,
            EventBody::PermissionRequest {
                request_id: format!("req-{sid}"),
                tool_name: "Bash".into(),
                title: "Run command".into(),
                title_detail: None,
                input: json!({ "command": "echo hi" }),
                options: vec![],
                questions: vec![],
            },
        );
        let perm_notifies = drain_notifies(&mut bus);
        assert_eq!(perm_notifies.len(), 1, "{sid} must emit EV_NOTIFY for PermissionRequest");
        assert_eq!(perm_notifies[0]["kind"], "permission");
        assert_eq!(perm_notifies[0]["sessionId"], sid);

        hub.emit(
            sid,
            0,
            EventBody::AsyncQuestion {
                id: format!("aq-{sid}"),
                questions: vec![yi_proto::Question {
                    id: format!("q-{sid}"),
                    header: "Clarify".into(),
                    question: "Proceed?".into(),
                    options: vec![],
                    multi_select: false,
                    allow_other: true,
                    secret: false,
                }],
            },
        );
        let aq_notifies = drain_notifies(&mut bus);
        assert_eq!(aq_notifies.len(), 1, "{sid} must emit EV_NOTIFY for AsyncQuestion");
        assert_eq!(aq_notifies[0]["kind"], "permission");
        assert_eq!(aq_notifies[0]["sessionId"], sid);
    }

    // 2) TurnEnd (normal, error, failed, interrupted, cancelled, rate_limit) emits ZERO EV_NOTIFY
    //    for ai_dispatched, legacy collab, and bot.role == "task", while still updating status/turn/events.
    for (reason, limited) in [
        ("end_turn", false),
        ("error", false),
        ("failed", false),
        ("interrupted", false),
        ("cancelled", false),
        ("error", true),
    ] {
        {
            let rt = hub.get("s-ai").unwrap();
            let mut info = rt.info.lock().unwrap();
            info.status = SessionStatus::Running;
            info.turn = Some(TurnInfo {
                started_at: 200,
                ended_at: None,
                activity: Some(yi_proto::TurnActivity {
                    name: "Bash".into(),
                    title: "working".into(),
                    at: 200,
                }),
                files_changed: 0,
                rejected: None,
            });
            rt.turn.lock().unwrap().limited = limited;
        }
        let mut bus2 = hub.bus.subscribe();
        hub.emit(
            "s-ai",
            0,
            EventBody::TurnEnd {
                stop_reason: Some(reason.into()),
                model: None,
            },
        );
        let mut saw_event = false;
        let mut saw_updated = false;
        let mut saw_notify = false;
        while let Ok(msg) = bus2.try_recv() {
            if msg.method == methods::EV_SESSION_EVENT
                && msg.params["event"]["kind"] == "turn_end"
            {
                saw_event = true;
            }
            if msg.method == methods::EV_SESSION_UPDATED && msg.params["id"] == "s-ai" {
                saw_updated = true;
            }
            if msg.method == methods::EV_NOTIFY {
                saw_notify = true;
            }
        }
        assert!(saw_event, "TurnEnd event must still publish for reason={reason} limited={limited}");
        assert!(saw_updated, "session.updated must still publish for reason={reason} limited={limited}");
        assert!(!saw_notify, "ai_dispatched must suppress EV_NOTIFY for reason={reason} limited={limited}");
        let info = hub.info("s-ai").unwrap();
        assert_eq!(info.status, SessionStatus::Idle);
        assert!(info.turn.as_ref().and_then(|t| t.ended_at).is_some());
        assert!(info.turn.as_ref().and_then(|t| t.activity.as_ref()).is_none());
    }

    for sid in ["s-collab", "s-task"] {
        let mut b = hub.bus.subscribe();
        hub.emit(
            sid,
            0,
            EventBody::TurnEnd {
                stop_reason: Some("end_turn".into()),
                model: None,
            },
        );
        assert!(
            drain_notifies(&mut b).is_empty(),
            "{sid} must suppress TurnEnd EV_NOTIFY"
        );
    }

    // 3) Positive controls: ordinary human session and bot main session (role=="bot") emit EV_NOTIFY(turn_end).
    for sid in ["s-human", "s-bot"] {
        let mut b = hub.bus.subscribe();
        hub.emit(
            sid,
            0,
            EventBody::TurnEnd {
                stop_reason: Some("end_turn".into()),
                model: None,
            },
        );
        let notifies = drain_notifies(&mut b);
        assert_eq!(notifies.len(), 1, "{sid} must still emit EV_NOTIFY on TurnEnd");
        assert_eq!(notifies[0]["kind"], "turn_end");
    }
}

#[test]
fn create_params_ignores_external_ai_dispatched_field() {
    let p_camel: CreateParams = serde_json::from_value(json!({
        "tool": "claude",
        "cwd": "/tmp",
        "aiDispatched": true
    }))
    .unwrap();
    assert!(!p_camel.ai_dispatched, "CreateParams.ai_dispatched must ignore external camelCase JSON");

    let p_snake: CreateParams = serde_json::from_value(json!({
        "tool": "claude",
        "cwd": "/tmp",
        "ai_dispatched": true
    }))
    .unwrap();
    assert!(!p_snake.ai_dispatched, "CreateParams.ai_dispatched must ignore external snake_case JSON");
}

#[test]
fn ai_dispatched_queue_takeover_merge_remove_clear_and_restore() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("hub.db");
    let store = Store::open(&db_path).unwrap();
    let hub = Hub::new(
        store,
        DaemonSettings {
            session_auto_rename: Some(false),
            ..Default::default()
        },
    );

    // 1) Queue while running -> current AI turn stays silent; dequeue triggers atomic takeover -> next turn notifies.
    let mut rx = live(&hub, "s-q-ai", SessionMode::Structured, SessionStatus::Running, 100);
    {
        let rt = hub.get("s-q-ai").unwrap();
        let mut info = rt.info.lock().unwrap();
        info.tool = ToolKind::Claude;
        info.ai_dispatched = true;
        info.turn = Some(TurnInfo {
            started_at: 100,
            ended_at: None,
            activity: None,
            files_changed: 0,
            rejected: None,
        });
        hub.store.save_session(&info).unwrap();
    }
    hub.send_with_delivery(
        "s-q-ai",
        "human queued follow-up",
        vec![],
        true,
        SendDelivery::Queue,
        None,
        vec![],
        true,
    )
    .unwrap();
    assert!(
        !hub.info("s-q-ai").unwrap().user_taken_over,
        "queuing a human message must NOT mark user_taken_over before delivery"
    );

    // Original AI turn ends silently; after_turn dequeues and delivers atomically.
    let mut bus = hub.bus.subscribe();
    hub.emit(
        "s-q-ai",
        0,
        EventBody::TurnEnd {
            stop_reason: Some("end_turn".into()),
            model: None,
        },
    );
    let mut notifies_after_ai = 0;
    while let Ok(msg) = bus.try_recv() {
        if msg.method == methods::EV_NOTIFY {
            notifies_after_ai += 1;
        }
    }
    assert_eq!(notifies_after_ai, 0, "in-flight AI turn must still end silently while human message is queued");

    let mut bus_deq = hub.bus.subscribe();
    hub.after_turn("s-q-ai", 0, Some("end_turn"));
    assert!(matches!(rx.try_recv(), Ok(AdapterCmd::Send(p)) if p.text == "human queued follow-up"));
    assert!(hub.info("s-q-ai").unwrap().user_taken_over);
    let mut saw_atomic_takeover = false;
    while let Ok(msg) = bus_deq.try_recv() {
        if msg.method == methods::EV_SESSION_UPDATED && msg.params["id"] == "s-q-ai" {
            if msg.params["userTakenOver"] == true {
                assert!(
                    msg.params["turn"]["endedAt"].is_null(),
                    "atomic takeover update must never expose stale turn.endedAt: {}",
                    msg.params
                );
                saw_atomic_takeover = true;
            }
        }
    }
    assert!(saw_atomic_takeover, "expected atomic EV_SESSION_UPDATED with userTakenOver=true and endedAt=null");

    let mut bus_human = hub.bus.subscribe();
    hub.emit(
        "s-q-ai",
        0,
        EventBody::TurnEnd {
            stop_reason: Some("end_turn".into()),
            model: None,
        },
    );
    let mut human_notifies = 0;
    while let Ok(msg) = bus_human.try_recv() {
        if msg.method == methods::EV_NOTIFY && msg.params["kind"] == "turn_end" {
            human_notifies += 1;
        }
    }
    assert_eq!(human_notifies, 1, "taken-over human turn must emit EV_NOTIFY(turn_end)");

    // 2) Removing or clearing a queued human message before delivery never sets user_taken_over.
    let _rx_rm = live(&hub, "s-q-rm", SessionMode::Structured, SessionStatus::Running, 100);
    {
        let rt = hub.get("s-q-rm").unwrap();
        let mut info = rt.info.lock().unwrap();
        info.tool = ToolKind::Claude;
        info.ai_dispatched = true;
        hub.store.save_session(&info).unwrap();
    }
    hub.send_with_delivery("s-q-rm", "cancel me", vec![], true, SendDelivery::Queue, None, vec![], true).unwrap();
    let qid = hub.info("s-q-rm").unwrap().queued[0].id.clone();
    hub.queue_action("s-q-rm", &json!({ "action": "remove", "id": qid })).unwrap();
    assert!(!hub.info("s-q-rm").unwrap().user_taken_over);

    hub.send_with_delivery("s-q-rm", "clear me", vec![], true, SendDelivery::Queue, None, vec![], true).unwrap();
    hub.queue_action("s-q-rm", &json!({ "action": "clear" })).unwrap();
    assert!(!hub.info("s-q-rm").unwrap().user_taken_over);

    // 3) mergeAll OR-merges human_takeover and lets human intent beat bot-engine origin on bot.role == "task".
    let mut rx_merge = live(&hub, "s-q-merge", SessionMode::Structured, SessionStatus::Running, 100);
    {
        let rt = hub.get("s-q-merge").unwrap();
        let mut info = rt.info.lock().unwrap();
        info.tool = ToolKind::Claude;
        info.bot = Some(BotLink {
            bot_id: "b1".into(),
            bot_name: "Bot".into(),
            role: "task".into(),
            task_id: Some("tk-merge".into()),
            client_id: String::new(),
        });
        hub.store.save_session(&info).unwrap();
    }
    hub.send_with_delivery(
        "s-q-merge",
        "bot msg",
        vec![],
        true,
        SendDelivery::Queue,
        Some("bot-engine".into()),
        vec![],
        false,
    )
    .unwrap();
    hub.send_with_delivery(
        "s-q-merge",
        "human override",
        vec![],
        true,
        SendDelivery::Queue,
        None,
        vec![],
        true,
    )
    .unwrap();
    hub.queue_action("s-q-merge", &json!({ "action": "mergeAll" })).unwrap();
    assert_eq!(hub.info("s-q-merge").unwrap().queued.len(), 1);
    hub.emit("s-q-merge", 0, EventBody::TurnEnd { stop_reason: Some("end_turn".into()), model: None });
    hub.after_turn("s-q-merge", 0, Some("end_turn"));
    assert!(matches!(rx_merge.try_recv(), Ok(AdapterCmd::Send(_))));
    assert!(
        hub.info("s-q-merge").unwrap().user_taken_over,
        "mergeAll containing a human message must take over even when merged with origin=bot-engine"
    );

    // 4) Restart persistence: Queued.human_takeover survives SQLite save + Hub::restore and applies on resume.
    let _rx_rest = live(&hub, "s-q-restore", SessionMode::Structured, SessionStatus::Running, 100);
    {
        let rt = hub.get("s-q-restore").unwrap();
        let mut info = rt.info.lock().unwrap();
        info.tool = ToolKind::Claude;
        info.ai_dispatched = true;
        hub.store.save_session(&info).unwrap();
    }
    hub.send_with_delivery(
        "s-q-restore",
        "survive restart",
        vec![],
        true,
        SendDelivery::Queue,
        None,
        vec![],
        true,
    )
    .unwrap();
    drop(hub);

    let hub2 = Hub::new(
        Store::open(&db_path).unwrap(),
        DaemonSettings {
            session_auto_rename: Some(false),
            ..Default::default()
        },
    );
    assert!(!hub2.info("s-q-restore").unwrap().user_taken_over);
    assert_eq!(hub2.info("s-q-restore").unwrap().queued.len(), 1);
    // Clear restart_interrupted so resume delivers the persisted queued item directly.
    hub2.interrupted_action("s-q-restore", "dismiss").unwrap();
    let mut rx_rest2 = crate::hub::test_attach_mock_adapter(&hub2, "s-q-restore", SessionStatus::Idle);
    hub2.queue_action("s-q-restore", &json!({ "action": "resume" })).unwrap();
    assert!(matches!(rx_rest2.try_recv(), Ok(AdapterCmd::Send(p)) if p.text == "survive restart"));
    assert!(
        hub2.info("s-q-restore").unwrap().user_taken_over,
        "Queued.human_takeover must persist across daemon restart and apply on resume delivery"
    );
}

#[test]
fn ai_dispatched_takeover_preflight_failures_and_after_commit_rollback() {
    let hub = Hub::new(Store::open_memory().unwrap(), DaemonSettings::default());

    // 1) Preflight failures: busy_transition_error, save_images, unknown agent, spec_for failure.
    let _rx_pre = live(&hub, "s-pre", SessionMode::Structured, SessionStatus::Idle, 100);
    {
        let rt = hub.get("s-pre").unwrap();
        let mut info = rt.info.lock().unwrap();
        info.tool = ToolKind::Claude;
        info.ai_dispatched = true;
        hub.store.save_session(&info).unwrap();
    }
    let rt_pre = hub.get("s-pre").unwrap();
    rt_pre.transitioning.store(true, Ordering::Release);
    assert!(hub.send_with_delivery("s-pre", "hi", vec![], false, SendDelivery::Auto, None, vec![], true).is_err());
    rt_pre.transitioning.store(false, Ordering::Release);
    assert!(!hub.info("s-pre").unwrap().user_taken_over);

    // Invalid image MIME fails save_images before commit.
    let bad_img = IncomingImage { data: "AAAA".into(), mime_type: "application/x-bad".into() };
    assert!(hub.send_with_delivery("s-pre", "hi", vec![bad_img], false, SendDelivery::Auto, None, vec![], true).is_err());
    assert!(!hub.info("s-pre").unwrap().user_taken_over);

    // Unregistered custom ACP agent fails pre-send resolution.
    {
        let mut info = rt_pre.info.lock().unwrap();
        info.agent = Some(AgentId::custom_acp("missing-acp").unwrap());
        info.tool = ToolKind::Acp;
        info.acp_agent_id = Some("missing-acp".into());
    }
    assert!(hub.send_with_delivery("s-pre", "hi", vec![], false, SendDelivery::Auto, None, vec![], true).is_err());
    assert!(!hub.info("s-pre").unwrap().user_taken_over);

    // spec_for failure on exited session never mutates user_taken_over.
    {
        let mut info = rt_pre.info.lock().unwrap();
        info.agent = None;
        info.tool = ToolKind::Claude;
        info.acp_agent_id = None;
        info.status = SessionStatus::Exited;
        rt_pre.proc.lock().unwrap().cmd = None;
        hub.store.save_session(&info).unwrap();
    }
    hub.fail_next_spec_for.store(true, Ordering::Release);
    assert!(hub.send_with_delivery("s-pre", "hi", vec![], false, SendDelivery::Auto, None, vec![], true).is_err());
    assert!(!hub.info("s-pre").unwrap().user_taken_over);
    assert!(!hub.store.load_sessions().unwrap().into_iter().find(|s| s.id == "s-pre").unwrap().user_taken_over);

    // 2) AfterCommit rollback for new turn on Idle AI-dispatched session:
    //    restores both prev_turn (ended_at = Some(555)) AND user_taken_over = false.
    let rx_idle = live(&hub, "s-ac-idle", SessionMode::Structured, SessionStatus::Idle, 555);
    {
        let rt = hub.get("s-ac-idle").unwrap();
        let mut info = rt.info.lock().unwrap();
        info.tool = ToolKind::Claude;
        info.ai_dispatched = true;
        info.turn = Some(TurnInfo {
            started_at: 500,
            ended_at: Some(555),
            activity: None,
            files_changed: 0,
            rejected: None,
        });
        hub.store.save_session(&info).unwrap();
    }
    let rx_idle_cell = std::sync::Mutex::new(Some(rx_idle));
    let hub_for_hook = hub.clone();
    *hub.after_user_emit_hook.lock().unwrap() = Some(Box::new(move |_| {
        drop(rx_idle_cell.lock().unwrap().take());
        hub_for_hook.fail_next_spec_for.store(true, Ordering::Release);
    }));
    assert!(
        hub.send_with_delivery("s-ac-idle", "dead channel", vec![], false, SendDelivery::Auto, None, vec![], true)
            .is_err()
    );
    let after_idle = hub.info("s-ac-idle").unwrap();
    assert!(!after_idle.user_taken_over, "AfterCommit failure must roll back user_taken_over");
    assert_eq!(after_idle.turn.as_ref().and_then(|t| t.ended_at), Some(555));
    assert!(
        !hub.store
            .load_sessions()
            .unwrap()
            .into_iter()
            .find(|s| s.id == "s-ac-idle")
            .unwrap()
            .user_taken_over
    );

    // 3) AfterCommit rollback for mid-turn steer (started_new_turn == false, user_taken_over_changed == true).
    let rx_steer = live(&hub, "s-ac-steer", SessionMode::Structured, SessionStatus::Running, 600);
    {
        let rt = hub.get("s-ac-steer").unwrap();
        let mut info = rt.info.lock().unwrap();
        info.tool = ToolKind::Claude;
        info.ai_dispatched = true;
        info.turn = Some(TurnInfo {
            started_at: 600,
            ended_at: None,
            activity: None,
            files_changed: 0,
            rejected: None,
        });
        hub.store.save_session(&info).unwrap();
    }
    let rx_steer_cell = std::sync::Mutex::new(Some(rx_steer));
    let hub_for_hook2 = hub.clone();
    *hub.after_user_emit_hook.lock().unwrap() = Some(Box::new(move |_| {
        drop(rx_steer_cell.lock().unwrap().take());
        hub_for_hook2.fail_next_spec_for.store(true, Ordering::Release);
    }));
    assert!(
        hub.send_with_delivery("s-ac-steer", "mid steer", vec![], true, SendDelivery::Steer, None, vec![], true)
            .is_err()
    );
    assert!(
        !hub.info("s-ac-steer").unwrap().user_taken_over,
        "AfterCommit failure on mid-turn steer must roll back user_taken_over"
    );

    // 4) AfterCommit rollback for bot-engine hand-back steer on bot.role == "task" with user_taken_over == true.
    let rx_bot = live(&hub, "s-ac-bot", SessionMode::Structured, SessionStatus::Running, 700);
    {
        let rt = hub.get("s-ac-bot").unwrap();
        let mut info = rt.info.lock().unwrap();
        info.tool = ToolKind::Claude;
        info.user_taken_over = true;
        info.bot = Some(BotLink {
            bot_id: "b1".into(),
            bot_name: "Bot".into(),
            role: "task".into(),
            task_id: Some("tk-ac".into()),
            client_id: String::new(),
        });
        info.turn = Some(TurnInfo {
            started_at: 700,
            ended_at: None,
            activity: None,
            files_changed: 0,
            rejected: None,
        });
        hub.store.save_session(&info).unwrap();
    }
    let rx_bot_cell = std::sync::Mutex::new(Some(rx_bot));
    let hub_for_hook3 = hub.clone();
    *hub.after_user_emit_hook.lock().unwrap() = Some(Box::new(move |_| {
        drop(rx_bot_cell.lock().unwrap().take());
        hub_for_hook3.fail_next_spec_for.store(true, Ordering::Release);
    }));
    assert!(
        hub.send_with_delivery(
            "s-ac-bot",
            "bot hand-back steer",
            vec![],
            true,
            SendDelivery::Steer,
            Some("bot-engine".into()),
            vec![],
            false,
        )
        .is_err()
    );
    assert!(
        hub.info("s-ac-bot").unwrap().user_taken_over,
        "AfterCommit failure on bot-engine hand-back must restore user_taken_over=true"
    );

    // 5) append_event failure rolls back user_taken_over via prev_info and skips EV_SESSION_UPDATED.
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("fail_append.db");
    let hub_db = Hub::new(Store::open(&db_path).unwrap(), DaemonSettings::default());
    let _rx_db = live(&hub_db, "s-append-fail", SessionMode::Structured, SessionStatus::Idle, 100);
    {
        let rt = hub_db.get("s-append-fail").unwrap();
        let mut info = rt.info.lock().unwrap();
        info.tool = ToolKind::Claude;
        info.ai_dispatched = true;
        info.cwd = dir.path().to_string_lossy().to_string();
        hub_db.store.save_session(&info).unwrap();
    }
    let raw = rusqlite::Connection::open(&db_path).unwrap();
    raw.execute(
        "CREATE TRIGGER fail_events_insert BEFORE INSERT ON events \
         BEGIN SELECT RAISE(ABORT, 'injected write failure'); END;",
        [],
    )
    .unwrap();
    drop(raw);
    let mut bus_db = hub_db.bus.subscribe();
    assert!(
        hub_db
            .send_with_delivery("s-append-fail", "human msg", vec![], false, SendDelivery::Auto, None, vec![], true)
            .is_err()
    );
    assert!(!hub_db.info("s-append-fail").unwrap().user_taken_over);
    assert!(
        !hub_db
            .store
            .load_sessions()
            .unwrap()
            .into_iter()
            .find(|s| s.id == "s-append-fail")
            .unwrap()
            .user_taken_over
    );
    while let Ok(msg) = bus_db.try_recv() {
        assert_ne!(msg.method, methods::EV_SESSION_UPDATED);
    }
}

#[tokio::test]
async fn bot_task_set_bot_and_internal_continuations_preserve_takeover_semantics() {
    let hub = Hub::new(Store::open_memory().unwrap(), DaemonSettings::default());
    let _rx = live(&hub, "s-adopt", SessionMode::Structured, SessionStatus::Idle, 100);
    {
        let rt = hub.get("s-adopt").unwrap();
        let mut info = rt.info.lock().unwrap();
        info.tool = ToolKind::Claude;
        info.ai_dispatched = true;
        info.user_taken_over = true;
        hub.store.save_session(&info).unwrap();
    }

    // Binding role == "bot" does NOT reset user_taken_over.
    hub.set_bot(
        "s-adopt",
        Some(BotLink {
            bot_id: "b1".into(),
            bot_name: "Bot".into(),
            role: "bot".into(),
            task_id: None,
            client_id: String::new(),
        }),
    )
    .unwrap();
    assert!(hub.info("s-adopt").unwrap().user_taken_over);

    // Binding role == "task" (bots.adoptSession) atomically resets user_taken_over, persists, and broadcasts.
    let mut bus = hub.bus.subscribe();
    let updated = hub
        .set_bot(
            "s-adopt",
            Some(BotLink {
                bot_id: "b1".into(),
                bot_name: "Bot".into(),
                role: "task".into(),
                task_id: Some("tk-adopted".into()),
                client_id: String::new(),
            }),
        )
        .unwrap();
    assert!(!updated.user_taken_over);
    assert!(updated.suppresses_completion_notice());
    let persisted = hub
        .store
        .load_sessions()
        .unwrap()
        .into_iter()
        .find(|s| s.id == "s-adopt")
        .unwrap();
    assert!(!persisted.user_taken_over);

    let mut saw_broadcast = false;
    while let Ok(msg) = bus.try_recv() {
        if msg.method == methods::EV_SESSION_UPDATED && msg.params["id"] == "s-adopt" {
            assert!(msg.params.get("userTakenOver").is_none());
            saw_broadcast = true;
        }
    }
    assert!(saw_broadcast);

    // Internal interrupted_action("continue") and hub.send do NOT trigger human takeover.
    let mut rx_after_bot = crate::hub::test_attach_mock_adapter(&hub, "s-adopt", SessionStatus::Idle);
    {
        let rt = hub.get("s-adopt").unwrap();
        rt.info.lock().unwrap().restart_interrupted = true;
    }
    hub.interrupted_action("s-adopt", "continue").unwrap();
    assert!(matches!(rx_after_bot.try_recv(), Ok(AdapterCmd::Send(_))));
    assert!(!hub.info("s-adopt").unwrap().user_taken_over);

    hub.send("s-adopt", "internal auto-resume", vec![], false, None).unwrap();
    assert!(matches!(rx_after_bot.try_recv(), Ok(AdapterCmd::Send(_))));
    assert!(!hub.info("s-adopt").unwrap().user_taken_over);

    let mut bus2 = hub.bus.subscribe();
    hub.emit("s-adopt", 0, EventBody::TurnEnd { stop_reason: Some("end_turn".into()), model: None });
    while let Ok(msg) = bus2.try_recv() {
        assert_ne!(msg.method, methods::EV_NOTIFY, "adopted Bot task must remain silent");
    }
}

#[test]
fn reconcile_unsealed_assistant_text_and_thinking_persist_normally() {
    use super::emit::{reconcile_sealed_segment, ReconcileOutcome};

    let mut sealed_map: HashMap<String, SealedSegment> = HashMap::new();
    assert_eq!(
        reconcile_sealed_segment(&mut sealed_map, "seg-1", "Normal reply".into(), false),
        ReconcileOutcome::Unsealed("Normal reply".into())
    );
    sealed_map.insert(
        "other-seg".into(),
        SealedSegment { text: "Prior".into(), truncated: false, seal_count: 1 },
    );
    assert_eq!(
        reconcile_sealed_segment(&mut sealed_map, "seg-2", "Unrelated thought".into(), true),
        ReconcileOutcome::Unsealed("Unrelated thought".into())
    );
    assert!(sealed_map.contains_key("other-seg"));

    // End-to-end: non-steer Thinking + AssistantText persist normally and clear live_thinking;
    // post-steer fresh segment persists via Unsealed; Deduplicated AssistantText skips persistence
    // WITHOUT clearing post-steer live_thinking.
    let (hub, em, _rx) = test_emitter();
    test_set_tool(&hub, "s", ToolKind::Claude);

    em.event(EventBody::ThinkingDelta {
        id: "t1".into(),
        delta: "First thought".into(),
        delta_seq: None,
        after_seq: None,
    });
    em.event(EventBody::Thinking { id: "t1".into(), text: "First thought".into() });
    em.event(EventBody::AssistantDelta {
        id: "a1".into(),
        delta: "Normal answer".into(),
        delta_seq: None,
        after_seq: None,
    });
    em.event(EventBody::ThinkingDelta {
        id: "t-stray".into(),
        delta: "stray".into(),
        delta_seq: None,
        after_seq: None,
    });
    em.event(EventBody::AssistantText { id: "a1".into(), text: "Normal answer".into() });
    {
        let rt = hub.get("s").unwrap();
        let turn_rt = rt.turn.lock().unwrap();
        assert!(turn_rt.live_thinking.is_empty(), "normal AssistantText must clear live_thinking");
        assert!(turn_rt.live_text.is_empty());
    }

    // Steer while streaming a2, then start post-steer live_thinking before duplicate a2 arrives.
    em.event(EventBody::AssistantDelta {
        id: "a2".into(),
        delta: "Pre-steer body".into(),
        delta_seq: None,
        after_seq: None,
    });
    let commit = hub.emit_user_message("s", "steer now".into(), vec![], None, false);
    assert!(commit.seq > 0);
    em.event(EventBody::ThinkingDelta {
        id: "t-post".into(),
        delta: "Post-steer reasoning".into(),
        delta_seq: None,
        after_seq: None,
    });
    // Exact duplicate finalization of a2 -> Deduplicated; must NOT wipe post-steer live_thinking.
    em.event(EventBody::AssistantText { id: "a2".into(), text: "Pre-steer body".into() });
    {
        let rt = hub.get("s").unwrap();
        let turn_rt = rt.turn.lock().unwrap();
        assert_eq!(turn_rt.live_thinking.segments.len(), 1);
        assert_eq!(turn_rt.live_thinking.segments[0].text, "Post-steer reasoning");
    }
    // Fresh post-steer segment a3 persists via Unsealed.
    em.event(EventBody::AssistantText { id: "a3".into(), text: "Post-steer answer".into() });

    let texts: Vec<(String, String)> = hub
        .backlog("s", 0)
        .unwrap()
        .into_iter()
        .filter_map(|e| match e.body {
            EventBody::AssistantText { id, text } => Some((id, text)),
            _ => None,
        })
        .collect();
    assert_eq!(
        texts,
        vec![
            ("a1".into(), "Normal answer".into()),
            ("a2:seal1".into(), "Pre-steer body".into()),
            ("a3".into(), "Post-steer answer".into()),
        ]
    );
}

#[test]
fn mid_turn_steer_whitespace_only_preserves_byte_continuity_and_zero_loss_on_trim() {
    let (hub, em, _rx) = test_emitter();
    test_set_tool(&hub, "s", ToolKind::Claude);

    // Subcase A: leading whitespace + 2 consecutive steers on same segment id "m1".
    em.event(EventBody::AssistantDelta {
        id: "m1".into(),
        delta: "\n\n".into(),
        delta_seq: None,
        after_seq: None,
    });
    hub.emit_user_message("s", "steer A1".into(), vec![], None, false);
    {
        let rt = hub.get("s").unwrap();
        let turn_rt = rt.turn.lock().unwrap();
        let sealed = turn_rt.sealed_text.get("m1").expect("leading whitespace must be recorded");
        assert_eq!(sealed.text, "\n\n");
        assert_eq!(sealed.seal_count, 0);
        assert!(turn_rt.live_text.is_empty());
    }
    em.event(EventBody::AssistantDelta {
        id: "m1".into(),
        delta: "Alpha".into(),
        delta_seq: None,
        after_seq: None,
    });
    hub.emit_user_message("s", "steer A2".into(), vec![], None, false);
    {
        let rt = hub.get("s").unwrap();
        let turn_rt = rt.turn.lock().unwrap();
        let sealed = turn_rt.sealed_text.get("m1").unwrap();
        assert_eq!(sealed.text, "\n\nAlpha");
        assert_eq!(sealed.seal_count, 1);
    }
    em.event(EventBody::AssistantText {
        id: "m1".into(),
        text: "\n\nAlpha Beta".into(),
    });

    let evs_a: Vec<(String, String)> = hub
        .backlog("s", 0)
        .unwrap()
        .into_iter()
        .filter_map(|e| match e.body {
            EventBody::AssistantText { id, text } => Some((id, text)),
            _ => None,
        })
        .collect();
    assert_eq!(
        evs_a,
        vec![("m1:seal1".into(), "Alpha".into()), ("m1".into(), " Beta".into())]
    );

    // Subcase B: mid-stream whitespace + 3 consecutive steers on "m-mid".
    em.event(EventBody::TurnEnd { stop_reason: None, model: None });
    let before_b = hub.info("s").unwrap().last_seq;
    em.event(EventBody::AssistantDelta {
        id: "m-mid".into(),
        delta: "Part A".into(),
        delta_seq: None,
        after_seq: None,
    });
    hub.emit_user_message("s", "steer B1".into(), vec![], None, false);
    em.event(EventBody::AssistantDelta {
        id: "m-mid".into(),
        delta: "\n\n".into(),
        delta_seq: None,
        after_seq: None,
    });
    hub.emit_user_message("s", "steer B2".into(), vec![], None, false);
    {
        let rt = hub.get("s").unwrap();
        let turn_rt = rt.turn.lock().unwrap();
        let sealed = turn_rt.sealed_text.get("m-mid").unwrap();
        assert_eq!(sealed.text, "Part A\n\n");
        assert_eq!(sealed.seal_count, 1, "whitespace-only steer must not bump seal_count");
    }
    em.event(EventBody::AssistantDelta {
        id: "m-mid".into(),
        delta: "Part B".into(),
        delta_seq: None,
        after_seq: None,
    });
    hub.emit_user_message("s", "steer B3".into(), vec![], None, false);
    em.event(EventBody::AssistantText {
        id: "m-mid".into(),
        text: "Part A\n\nPart B\n\nPart C".into(),
    });
    let evs_b: Vec<(String, String)> = hub
        .backlog("s", before_b)
        .unwrap()
        .into_iter()
        .filter_map(|e| match e.body {
            EventBody::AssistantText { id, text } => Some((id, text)),
            _ => None,
        })
        .collect();
    assert_eq!(
        evs_b,
        vec![
            ("m-mid:seal1".into(), "Part A".into()),
            ("m-mid:seal2".into(), "Part B".into()),
            ("m-mid".into(), "\n\nPart C".into()),
        ]
    );

    // Subcase C1: adapter self-trims leading whitespace -> Rule 6 preserves full "Alpha" with zero loss.
    em.event(EventBody::TurnEnd { stop_reason: None, model: None });
    let before_c1 = hub.info("s").unwrap().last_seq;
    em.event(EventBody::AssistantDelta {
        id: "m2".into(),
        delta: "\n\n".into(),
        delta_seq: None,
        after_seq: None,
    });
    hub.emit_user_message("s", "steer C1".into(), vec![], None, false);
    em.event(EventBody::AssistantText {
        id: "m2".into(),
        text: "Alpha".into(),
    });
    let evs_c1: Vec<(String, String)> = hub
        .backlog("s", before_c1)
        .unwrap()
        .into_iter()
        .filter_map(|e| match e.body {
            EventBody::AssistantText { id, text } => Some((id, text)),
            _ => None,
        })
        .collect();
    assert_eq!(evs_c1, vec![("m2".into(), "Alpha".into())]);

    // Subcase C2: Steer 1 ("\n\n") -> "Alpha" -> Steer 2 -> adapter self-trimmed final "Alpha" deduplicates via Rule 2.
    em.event(EventBody::TurnEnd { stop_reason: None, model: None });
    let before_c2 = hub.info("s").unwrap().last_seq;
    em.event(EventBody::AssistantDelta {
        id: "m3".into(),
        delta: "\n\n".into(),
        delta_seq: None,
        after_seq: None,
    });
    hub.emit_user_message("s", "steer C2a".into(), vec![], None, false);
    em.event(EventBody::AssistantDelta {
        id: "m3".into(),
        delta: "Alpha".into(),
        delta_seq: None,
        after_seq: None,
    });
    hub.emit_user_message("s", "steer C2b".into(), vec![], None, false);
    em.event(EventBody::AssistantText {
        id: "m3".into(),
        text: "Alpha".into(),
    });
    let evs_c2: Vec<(String, String)> = hub
        .backlog("s", before_c2)
        .unwrap()
        .into_iter()
        .filter_map(|e| match e.body {
            EventBody::AssistantText { id, text } => Some((id, text)),
            _ => None,
        })
        .collect();
    assert_eq!(evs_c2, vec![("m3:seal1".into(), "Alpha".into())]);
}

#[test]
fn persist_lock_serializes_concurrent_deltas_and_mid_turn_steer_without_loss() {
    let (hub, em, _rx) = test_emitter();
    test_set_tool(&hub, "s", ToolKind::Claude);
    let mut bus = hub.bus.subscribe();

    let total_chunks = 60usize;
    let hub_steer = hub.clone();
    let em_delta = em.clone();

    let barrier = Arc::new(std::sync::Barrier::new(2));
    let b1 = barrier.clone();
    let b2 = barrier.clone();

    let delta_handle = std::thread::spawn(move || {
        for i in 0..total_chunks {
            if i == 15 {
                b1.wait();
            }
            em_delta.event(EventBody::AssistantDelta {
                id: "seg-1".into(),
                delta: format!("[{i:02}]"),
                delta_seq: None,
                after_seq: None,
            });
            if i >= 15 && i < 25 {
                std::thread::yield_now();
            }
        }
    });

    let steer_handle = std::thread::spawn(move || {
        b2.wait();
        hub_steer.emit_user_message("s", "mid-turn steer".into(), vec![], None, false)
    });

    delta_handle.join().unwrap();
    let commit = steer_handle.join().unwrap();
    let user_seq = commit.seq;
    assert!(user_seq >= 2, "seal event must precede UserMessage");

    let expected_full: String = (0..total_chunks).map(|i| format!("[{i:02}]")).collect();
    em.event(EventBody::AssistantText {
        id: "seg-1".into(),
        text: expected_full.clone(),
    });

    // Inspect broadcast ordering: all pre-seal deltas appear before :seal1, then UserMessage,
    // then the first post-steer delta MUST have delta_seq == 1 and after_seq == user_seq.
    let mut saw_seal = false;
    let mut saw_user = false;
    let mut first_post_delta: Option<(u64, i64)> = None;
    let mut pre_delta_buf = String::new();
    let mut post_delta_buf = String::new();
    while let Ok(msg) = bus.try_recv() {
        if msg.method != methods::EV_SESSION_EVENT {
            continue;
        }
        let ev: Event = serde_json::from_value(msg.params["event"].clone()).unwrap();
        match ev.body {
            EventBody::AssistantDelta { id, delta, delta_seq, after_seq } if id == "seg-1" => {
                if !saw_seal {
                    pre_delta_buf.push_str(&delta);
                } else {
                    assert!(saw_user, "no delta may interleave between :seal1 and UserMessage");
                    if first_post_delta.is_none() {
                        first_post_delta = Some((delta_seq.unwrap(), after_seq.unwrap()));
                    }
                    post_delta_buf.push_str(&delta);
                }
            }
            EventBody::AssistantText { id, .. } if id == "seg-1:seal1" => {
                assert!(!saw_user, ":seal1 must broadcast before UserMessage");
                saw_seal = true;
            }
            EventBody::UserMessage { text, .. } if text == "mid-turn steer" => {
                assert!(saw_seal, "UserMessage must broadcast after :seal1");
                assert_eq!(ev.seq, user_seq);
                saw_user = true;
            }
            _ => {}
        }
    }
    assert!(saw_seal && saw_user);
    if !post_delta_buf.is_empty() {
        assert_eq!(first_post_delta, Some((1, user_seq)));
    }
    assert_eq!(format!("{pre_delta_buf}{post_delta_buf}"), expected_full);

    // SQLite persisted AssistantText parts concatenate to the exact full text with zero loss or dup.
    let evs = hub.backlog("s", 0).unwrap();
    let seal_ev = evs
        .iter()
        .find(|e| matches!(&e.body, EventBody::AssistantText { id, .. } if id == "seg-1:seal1"))
        .unwrap();
    let user_ev = evs
        .iter()
        .find(|e| matches!(&e.body, EventBody::UserMessage { text, .. } if text == "mid-turn steer"))
        .unwrap();
    assert!(seal_ev.seq < user_ev.seq);
    let persisted_joined: String = evs
        .iter()
        .filter_map(|e| match &e.body {
            EventBody::AssistantText { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(persisted_joined, expected_full);
}

#[test]
fn mid_turn_steer_clears_whitespace_only_live_segment_so_post_steer_delta_gets_user_after_seq() {
    let (hub, em, _rx) = test_emitter();
    test_set_tool(&hub, "s", ToolKind::Claude);

    let tool_seq = hub.emit_returning_seq("s", 0, tool_call("t1", "Bash", "ls", &[]));
    assert!(tool_seq > 0);

    let mut bus = hub.bus.subscribe();
    em.event(EventBody::AssistantDelta {
        id: "s1".into(),
        delta: "\n\n  ".into(),
        delta_seq: None,
        after_seq: None,
    });
    let commit = hub.emit_user_message("s", "steer".into(), vec![], None, false);
    assert_eq!(commit.seq, tool_seq + 1, "whitespace-only segment must not emit persisted AssistantText");

    em.event(EventBody::AssistantDelta {
        id: "s1".into(),
        delta: "Post-steer reply".into(),
        delta_seq: None,
        after_seq: None,
    });

    let mut post_meta = None;
    while let Ok(msg) = bus.try_recv() {
        if msg.method != methods::EV_SESSION_EVENT {
            continue;
        }
        let ev: Event = serde_json::from_value(msg.params["event"].clone()).unwrap();
        if let EventBody::AssistantDelta { id, delta, delta_seq, after_seq } = ev.body {
            if id == "s1" && delta == "Post-steer reply" {
                post_meta = Some((delta_seq, after_seq));
            }
        }
    }
    assert_eq!(post_meta, Some((Some(1), Some(commit.seq))));
}

#[test]
fn relaunch_and_launch_if_stopped_clear_sealed_segments_preventing_cross_gen_id_collision() {
    let dir = tempfile::tempdir().unwrap();
    let accounts = Arc::new(crate::accounts::test_manager(
        dir.path().join("base"),
        dir.path().join("home"),
    ));
    let hub = Hub::with_accounts(Store::open_memory().unwrap(), DaemonSettings::default(), accounts);
    test_hold_launches(&hub);
    let _rx = live(&hub, "s-gen", SessionMode::Structured, SessionStatus::Running, 100);
    {
        let rt = hub.get("s-gen").unwrap();
        let mut info = rt.info.lock().unwrap();
        info.tool = ToolKind::Claude;
        info.cwd = dir.path().to_string_lossy().to_string();
        hub.store.save_session(&info).unwrap();
    }

    // Gen 1 produces "<sid>-1" and seals it on steer.
    let gen1 = hub.get("s-gen").unwrap().proc.lock().unwrap().generation;
    hub.emit(
        "s-gen",
        gen1,
        EventBody::AssistantDelta {
            id: "s-gen-1".into(),
            delta: "Done.".into(),
            delta_seq: None,
            after_seq: None,
        },
    );
    hub.emit_user_message("s-gen", "steer gen 1".into(), vec![], None, false);
    assert!(hub.get("s-gen").unwrap().turn.lock().unwrap().sealed_text.contains_key("s-gen-1"));

    // Relaunch to gen 2: launch_inner must clear live_* and sealed_*.
    let rt_gen = hub.get("s-gen").unwrap();
    hub.relaunch(&rt_gen).unwrap();
    let gen2 = hub.get("s-gen").unwrap().proc.lock().unwrap().generation;
    assert!(gen2 > gen1);
    {
        let rt = hub.get("s-gen").unwrap();
        let turn_rt = rt.turn.lock().unwrap();
        assert!(turn_rt.live_text.is_empty());
        assert!(turn_rt.live_thinking.is_empty());
        assert!(turn_rt.sealed_text.is_empty());
        assert!(turn_rt.sealed_thinking.is_empty());
    }

    // Gen 2 reuses segment id "s-gen-1" with identical text "Done." -> must persist via Unsealed!
    hub.emit(
        "s-gen",
        gen2,
        EventBody::AssistantText { id: "s-gen-1".into(), text: "Done.".into() },
    );
    let texts: Vec<(String, String)> = hub
        .backlog("s-gen", 0)
        .unwrap()
        .into_iter()
        .filter_map(|e| match e.body {
            EventBody::AssistantText { id, text } => Some((id, text)),
            _ => None,
        })
        .collect();
    assert_eq!(
        texts,
        vec![("s-gen-1:seal1".into(), "Done.".into()), ("s-gen-1".into(), "Done.".into())]
    );

    // Verify ResetKind::ModeSwitch clears sealed_* WITHOUT resetting last_event_ts,
    // whereas ResetKind::Clear clears sealed_* AND resets last_event_ts to 0.
    let rt = hub.get("s-gen").unwrap();
    rt.turn.lock().unwrap().sealed_text.insert(
        "s-gen-2".into(),
        SealedSegment { text: "abc".into(), truncated: false, seal_count: 1 },
    );
    rt.last_event_ts.store(123_456, Ordering::Release);
    rt.reset_runtime_state(ResetKind::ModeSwitch);
    assert!(rt.turn.lock().unwrap().sealed_text.is_empty());
    assert_eq!(rt.last_event_ts.load(Ordering::Acquire), 123_456);

    rt.turn.lock().unwrap().sealed_thinking.insert(
        "t-1".into(),
        SealedSegment { text: "think".into(), truncated: false, seal_count: 1 },
    );
    rt.reset_runtime_state(ResetKind::Clear);
    assert!(rt.turn.lock().unwrap().sealed_thinking.is_empty());
    assert_eq!(rt.last_event_ts.load(Ordering::Acquire), 0);
}

#[test]
fn consecutive_truncated_512k_steers_keep_bounded_continuous_tail_anchor_and_use_rfind() {
    use super::emit::{append_sealed_bytes, reconcile_sealed_segment, ReconcileOutcome};

    let mut sealed_map = HashMap::new();
    let repeated = "REPEATED_PHRASE_BLOCK_0123456789\n";
    let mut part1 = String::with_capacity(600 * 1024);
    while part1.len() < 600 * 1024 {
        part1.push_str(repeated);
    }
    let tail1_start = part1.len() - LIVE_STREAM_MAX_BYTES;
    let tail1 = part1[tail1_start..].to_string();
    append_sealed_bytes(
        &mut sealed_map,
        &LiveStreamSegment {
            id: "s1".into(),
            text: tail1,
            seq: 1,
            after_seq: 1,
            started_at: 1000,
            truncated: true,
        },
        LIVE_STREAM_MAX_BYTES,
        true,
    );

    let mut part2 = String::with_capacity(600 * 1024);
    while part2.len() < 600 * 1024 {
        part2.push_str(repeated);
    }
    part2.push_str("UNIQUE_END_OF_SECOND_SEAL");
    let mut tail2_cut = part2.len() - LIVE_STREAM_MAX_BYTES;
    while !part2.is_char_boundary(tail2_cut) {
        tail2_cut += 1;
    }
    let tail2 = part2[tail2_cut..].to_string();
    append_sealed_bytes(
        &mut sealed_map,
        &LiveStreamSegment {
            id: "s1".into(),
            text: tail2.clone(),
            seq: 2,
            after_seq: 3,
            started_at: 2000,
            truncated: true,
        },
        LIVE_STREAM_MAX_BYTES,
        true,
    );

    let entry = sealed_map.get("s1").unwrap();
    assert!(entry.truncated);
    assert!(entry.text.len() <= LIVE_STREAM_MAX_BYTES);
    assert_eq!(entry.text, tail2, "second truncated slice replaces prior anchor with zero mid-gap");

    let full = format!("{part1}{part2}final tail");
    let out = reconcile_sealed_segment(&mut sealed_map, "s1", full, false);
    assert_eq!(out, ReconcileOutcome::Remainder("final tail".into()));

    // Untruncated contiguous overflow (500K + 20K) slides window in place to 512 KiB continuous tail.
    let mut map2 = HashMap::new();
    let chunk_a = "A".repeat(500 * 1024);
    let chunk_b = "B".repeat(20 * 1024);
    append_sealed_bytes(
        &mut map2,
        &LiveStreamSegment {
            id: "s2".into(),
            text: chunk_a.clone(),
            seq: 1,
            after_seq: 1,
            started_at: 1000,
            truncated: false,
        },
        LIVE_STREAM_MAX_BYTES,
        true,
    );
    append_sealed_bytes(
        &mut map2,
        &LiveStreamSegment {
            id: "s2".into(),
            text: chunk_b.clone(),
            seq: 2,
            after_seq: 2,
            started_at: 2000,
            truncated: false,
        },
        LIVE_STREAM_MAX_BYTES,
        true,
    );
    let e2 = map2.get("s2").unwrap();
    assert!(e2.truncated);
    assert_eq!(e2.text.len(), LIVE_STREAM_MAX_BYTES);
    assert!(e2.text.ends_with(&chunk_b));
    let full2 = format!("{chunk_a}{chunk_b}after overflow");
    assert_eq!(
        reconcile_sealed_segment(&mut map2, "s2", full2, false),
        ReconcileOutcome::Remainder("after overflow".into())
    );

    // Explicit rfind vs find discriminator: the truncated anchor appears twice in `full_repeated`
    // and never starts at byte 0 (so Rule 1 strip_prefix cannot match). Regressing Rule 5 from
    // `rfind` back to `find` would return `"MIDDLE\n{anchor}final tail"` and fail immediately.
    let anchor = "REPEATED_TRUNCATED_ANCHOR_MARKER";
    let mut rfind_map = HashMap::new();
    rfind_map.insert(
        "s-rfind".into(),
        SealedSegment {
            text: anchor.into(),
            truncated: true,
            seal_count: 2,
        },
    );
    let full_repeated = format!("INTRO\n{anchor}MIDDLE\n{anchor}final tail");
    assert_ne!(
        full_repeated.find(anchor),
        full_repeated.rfind(anchor),
        "test fixture must distinguish find from rfind"
    );
    assert_eq!(
        reconcile_sealed_segment(&mut rfind_map, "s-rfind", full_repeated, false),
        ReconcileOutcome::Remainder("final tail".into())
    );
}

#[test]
fn append_sealed_bytes_ignores_empty_truncated_segments_and_preserves_utf8_boundaries() {
    use super::emit::{append_sealed_bytes, reconcile_sealed_segment, ReconcileOutcome};

    // 1) Empty truncated slice (e.g. a segment head-drained to empty on multi-segment eviction)
    // must NOT clear an already sealed prefix or insert an empty dirty entry.
    let mut map = HashMap::new();
    append_sealed_bytes(
        &mut map,
        &LiveStreamSegment {
            id: "s1".into(),
            text: "Previous part".into(),
            seq: 1,
            after_seq: 1,
            started_at: 1000,
            truncated: false,
        },
        LIVE_STREAM_MAX_BYTES,
        true,
    );
    append_sealed_bytes(
        &mut map,
        &LiveStreamSegment {
            id: "s1".into(),
            text: String::new(),
            seq: 2,
            after_seq: 2,
            started_at: 2000,
            truncated: true,
        },
        LIVE_STREAM_MAX_BYTES,
        false,
    );
    let kept = map.get("s1").expect("existing sealed prefix must remain intact");
    assert_eq!(kept.text, "Previous part");
    assert!(!kept.truncated);
    assert_eq!(kept.seal_count, 1);
    assert_eq!(
        reconcile_sealed_segment(&mut map, "s1", "Previous part + trailing".into(), false),
        ReconcileOutcome::Remainder(" + trailing".into())
    );

    append_sealed_bytes(
        &mut map,
        &LiveStreamSegment {
            id: "s-empty-trunc".into(),
            text: String::new(),
            seq: 1,
            after_seq: 1,
            started_at: 1000,
            truncated: true,
        },
        LIVE_STREAM_MAX_BYTES,
        false,
    );
    assert!(!map.contains_key("s-empty-trunc"), "empty truncated slice must not create a dirty entry");

    // When `max_bytes` is smaller than the trailing 4-byte scalar, `seg_tail` is empty -> safe no-op.
    append_sealed_bytes(
        &mut map,
        &LiveStreamSegment {
            id: "s-tiny-cap".into(),
            text: "\u{1F680}".into(),
            seq: 1,
            after_seq: 1,
            started_at: 1000,
            truncated: false,
        },
        2,
        false,
    );
    assert!(!map.contains_key("s-tiny-cap"));

    // 2) Single-segment `tail_utf8_start` cut landing strictly inside 2-, 3-, and 4-byte UTF-8 scalars.
    // Layout: "aa" (2) + "\u{00E9}" (2) + "\u{2014}" (3) + "\u{1F680}" (4) + "end" (3) = 14 bytes.
    let multi = "aa\u{00E9}\u{2014}\u{1F680}end";
    assert_eq!(multi.len(), 14);
    for (max_bytes, expected_tail) in [
        (11usize, "\u{2014}\u{1F680}end"), // raw cut=3 inside 2-byte U+00E9 [2..4] -> advances to 4
        (9usize, "\u{1F680}end"),          // raw cut=5 inside 3-byte U+2014 [4..7] -> advances to 7
        (5usize, "end"),                   // raw cut=9 inside 4-byte U+1F680 [7..11] -> advances to 11
    ] {
        let mut um = HashMap::new();
        append_sealed_bytes(
            &mut um,
            &LiveStreamSegment {
                id: "u1".into(),
                text: multi.into(),
                seq: 1,
                after_seq: 1,
                started_at: 1000,
                truncated: false,
            },
            max_bytes,
            true,
        );
        let e = um.get("u1").unwrap();
        assert!(e.truncated);
        assert!(e.text.len() <= max_bytes);
        assert_eq!(e.text, expected_tail);
        assert_eq!(
            reconcile_sealed_segment(&mut um, "u1", format!("{multi} + rest"), false),
            ReconcileOutcome::Remainder(" + rest".into())
        );
    }

    // 3) Consecutive two-segment contiguous overflow triggering `entry.text.drain(..cut)`
    // inside 3-byte (U+2014) and 4-byte (U+1F680) UTF-8 scalar boundaries.
    // part_a: "x" (1) + "\u{2014}" (3) + "\u{1F680}" (4) + "\u{00E9}" (2) + "mid" (3) = 13 bytes.
    // part_b: "tail" (4) + "\u{1F680}" (4) = 8 bytes.
    let part_a = "x\u{2014}\u{1F680}\u{00E9}mid";
    let part_b = "tail\u{1F680}";
    assert_eq!((part_a.len(), part_b.len()), (13, 8));
    for (max_bytes, expected_tail) in [
        // keep_from_entry = 15 - 8 = 7 -> raw cut=6 inside 4-byte U+1F680 [4..8] -> drains ..8
        (15usize, "\u{00E9}midtail\u{1F680}"),
        // keep_from_entry = 19 - 8 = 11 -> raw cut=2 inside 3-byte U+2014 [1..4] -> drains ..4
        (19usize, "\u{1F680}\u{00E9}midtail\u{1F680}"),
    ] {
        let mut um2 = HashMap::new();
        append_sealed_bytes(
            &mut um2,
            &LiveStreamSegment {
                id: "u2".into(),
                text: part_a.into(),
                seq: 1,
                after_seq: 1,
                started_at: 1000,
                truncated: false,
            },
            max_bytes,
            true,
        );
        append_sealed_bytes(
            &mut um2,
            &LiveStreamSegment {
                id: "u2".into(),
                text: part_b.into(),
                seq: 2,
                after_seq: 2,
                started_at: 2000,
                truncated: false,
            },
            max_bytes,
            true,
        );
        let e = um2.get("u2").unwrap();
        assert!(e.truncated);
        assert!(e.text.len() <= max_bytes);
        assert_eq!(e.text, expected_tail);
        assert_eq!(
            reconcile_sealed_segment(&mut um2, "u2", format!("{part_a}{part_b} + after"), false),
            ReconcileOutcome::Remainder(" + after".into())
        );
    }
}

#[test]
fn reconcile_thinking_superset_whitespace_isolation_empty_id_and_multiblock() {
    use super::emit::{reconcile_sealed_segment, ReconcileOutcome};

    // 1) Thinking superset dedup (summary + raw detail streamed under same itemId; finalized retains only summary).
    let mut tmap = HashMap::new();
    tmap.insert(
        "r1".into(),
        SealedSegment {
            text: "Summary A\nRaw detail B".into(),
            truncated: false,
            seal_count: 1,
        },
    );
    assert_eq!(
        reconcile_sealed_segment(&mut tmap, "r1", "Summary A".into(), true),
        ReconcileOutcome::Deduplicated
    );

    // Reverse order (raw detail followed by summary at tail).
    tmap.insert(
        "r2".into(),
        SealedSegment {
            text: "Raw detail B\nSummary A".into(),
            truncated: false,
            seal_count: 1,
        },
    );
    assert_eq!(
        reconcile_sealed_segment(&mut tmap, "r2", "Summary A".into(), true),
        ReconcileOutcome::Deduplicated
    );

    // 2) AssistantText NEVER enables whitespace_flexible so Markdown indentation is never corrupted.
    let mut amap = HashMap::new();
    amap.insert(
        "md1".into(),
        SealedSegment { text: "code block".into(), truncated: false, seal_count: 1 },
    );
    assert_eq!(
        reconcile_sealed_segment(&mut amap, "md1", "  code   block\n    indented()".into(), false),
        ReconcileOutcome::Remainder("  code   block\n    indented()".into())
    );

    // 3) Empty-id "" eviction: never re-inserted to pollute subsequent ":2" messages.
    let mut emap = HashMap::new();
    emap.insert(
        "".into(),
        SealedSegment { text: "First blockSecond block".into(), truncated: false, seal_count: 1 },
    );
    let r1 = reconcile_sealed_segment(&mut emap, ":1", "First block".into(), false);
    assert!(!emap.contains_key(""), "empty key must be evicted unconditionally");
    assert_eq!(r1, ReconcileOutcome::Remainder("First block".into()));
    let r2 = reconcile_sealed_segment(&mut emap, ":2", "Second block".into(), false);
    assert_eq!(r2, ReconcileOutcome::Unsealed("Second block".into()));

    // 4) Multi-block suffixed exact continuation ("msg_1:1" followed by "msg_1:2").
    let mut mmap = HashMap::new();
    mmap.insert(
        "msg_1".into(),
        SealedSegment { text: "Block 1Block 2 part".into(), truncated: false, seal_count: 1 },
    );
    assert_eq!(
        reconcile_sealed_segment(&mut mmap, "msg_1:1", "Block 1".into(), false),
        ReconcileOutcome::Deduplicated
    );
    assert_eq!(mmap.get("msg_1").unwrap().text, "Block 2 part");
    assert_eq!(
        reconcile_sealed_segment(&mut mmap, "msg_1:2", "Block 2 part + rest".into(), false),
        ReconcileOutcome::Remainder(" + rest".into())
    );
    assert!(!mmap.contains_key("msg_1"));
}

#[test]
fn sealed_timestamp_stays_monotonic_and_never_regresses_info_updated_at() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("ts_mono.db");
    let store = Store::open(&db_path).unwrap();
    let accounts = Arc::new(crate::accounts::test_manager(
        dir.path().join("base"),
        dir.path().join("home"),
    ));
    let hub = Hub::with_accounts(store, DaemonSettings::default(), accounts);
    let sid = "ffffffff-0000-0000-0000-000000000091";
    let _rx = live(&hub, sid, SessionMode::Structured, SessionStatus::Running, 100);
    {
        let rt = hub.get(sid).unwrap();
        let mut info = rt.info.lock().unwrap();
        info.tool = ToolKind::Claude;
        info.cwd = dir.path().to_string_lossy().to_string();
        hub.store.save_session(&info).unwrap();
    }

    // Emit initial event to establish last_event_ts.
    hub.emit(sid, 0, tool_call("t1", "Bash", "echo hi", &[]));
    let rt = hub.get(sid).unwrap();
    let prev_ts = rt.last_event_ts.load(Ordering::Acquire);
    assert!(prev_ts > 0);

    // Non-event metadata update (rename) must NOT pollute last_event_ts.
    hub.rename(sid, "Custom Title").unwrap();
    assert_eq!(rt.last_event_ts.load(Ordering::Acquire), prev_ts);

    // Core backdating semantics: when `last_event_ts < started_at < now`, the sealed event MUST
    // inherit `seg.started_at` (strictly earlier than `user_ev.ts`) so tool group durations stay accurate.
    let now = now_ms();
    let floor_ts = now - 60_000;
    let started_at = now - 30_000;
    rt.last_event_ts.store(floor_ts, Ordering::Release);
    {
        let mut turn_rt = rt.turn.lock().unwrap();
        turn_rt.live_text.push("s-backdate", "Pre-steer backdated output", started_at, 1, LIVE_STREAM_MAX_BYTES);
    }
    let backdate_commit = hub.emit_user_message(sid, "steer backdate".into(), vec![], None, false);
    assert!(backdate_commit.seq > 0);
    {
        let evs = hub.backlog(sid, 0).unwrap();
        let seal_bd = evs
            .iter()
            .find(|e| matches!(&e.body, EventBody::AssistantText { id, .. } if id == "s-backdate:seal1"))
            .unwrap();
        let user_bd = evs
            .iter()
            .find(|e| matches!(&e.body, EventBody::UserMessage { text, .. } if text == "steer backdate"))
            .unwrap();
        assert_eq!(
            seal_bd.ts, started_at,
            "sealed_ts must backdate exactly to seg.started_at when last_event_ts < started_at < now"
        );
        assert!(seal_bd.ts < user_bd.ts, "backdated sealed_ts must be strictly earlier than user_ev.ts");
    }

    // Clamp & non-regression check: an artificially earlier `started_at` clamps to `last_event_ts`,
    // and an already higher `info.updated_at` must never regress.
    let floor_after_bd = rt.last_event_ts.load(Ordering::Acquire);
    let high_updated_at = now_ms() + 60_000;
    rt.info.lock().unwrap().updated_at = high_updated_at;
    {
        let mut turn_rt = rt.turn.lock().unwrap();
        turn_rt.live_text.push("s1", "Pre-steer output", floor_after_bd - 5_000, backdate_commit.seq, LIVE_STREAM_MAX_BYTES);
    }

    let commit = hub.emit_user_message(sid, "steer".into(), vec![], None, false);
    assert!(commit.seq > 0);

    let evs = hub.backlog(sid, 0).unwrap();
    let seal_ev = evs
        .iter()
        .find(|e| matches!(&e.body, EventBody::AssistantText { id, .. } if id == "s1:seal1"))
        .unwrap();
    let user_ev = evs
        .iter()
        .find(|e| matches!(&e.body, EventBody::UserMessage { text, .. } if text == "steer"))
        .unwrap();
    assert!(seal_ev.ts >= floor_after_bd, "sealed_ts must be >= last_event_ts");
    assert!(seal_ev.ts <= user_ev.ts, "sealed_ts must be <= user_ts");
    assert!(
        hub.info(sid).unwrap().updated_at >= high_updated_at,
        "info.updated_at must never regress"
    );
}

#[test]
fn seal_append_failure_aborts_user_message_without_out_of_order_write() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("seal_fail.db");
    let store = Store::open(&db_path).unwrap();
    let accounts = Arc::new(crate::accounts::test_manager(
        dir.path().join("base"),
        dir.path().join("home"),
    ));
    let hub = Hub::with_accounts(store, DaemonSettings::default(), accounts);
    let sid = "ffffffff-0000-0000-0000-000000000092";
    let _rx = live(&hub, sid, SessionMode::Structured, SessionStatus::Running, 100);
    {
        let rt = hub.get(sid).unwrap();
        let mut info = rt.info.lock().unwrap();
        info.tool = ToolKind::Claude;
        info.cwd = dir.path().to_string_lossy().to_string();
        hub.store.save_session(&info).unwrap();
    }

    hub.emit(
        sid,
        0,
        EventBody::AssistantDelta {
            id: "seg-fail".into(),
            delta: "In-flight reply".into(),
            delta_seq: None,
            after_seq: None,
        },
    );
    let seq_before = hub.info(sid).unwrap().last_seq;

    let raw = rusqlite::Connection::open(&db_path).unwrap();
    raw.execute(
        "CREATE TRIGGER fail_seal_insert BEFORE INSERT ON events \
         BEGIN SELECT RAISE(ABORT, 'injected seal write failure'); END;",
        [],
    )
    .unwrap();
    drop(raw);

    let commit = hub.emit_user_message(sid, "must abort".into(), vec![], None, false);
    assert_eq!(commit.seq, 0, "seal write failure must abort UserMessage commit");
    assert_eq!(hub.info(sid).unwrap().last_seq, seq_before);
    assert!(hub.backlog(sid, 0).unwrap().is_empty());
    let rt = hub.get(sid).unwrap();
    let turn_rt = rt.turn.lock().unwrap();
    assert_eq!(turn_rt.live_text.segments.len(), 1);
    assert_eq!(turn_rt.live_text.segments[0].text, "In-flight reply");
    assert!(turn_rt.sealed_text.is_empty());
}

#[test]
fn mid_turn_steer_seals_live_text_and_thinking_before_user_message_and_deduplicates_flush() {
    let (hub, em, _rx) = test_emitter();
    test_set_tool(&hub, "s", ToolKind::Claude);

    em.event(EventBody::ThinkingDelta {
        id: "th-1".into(),
        delta: "Checking environment".into(),
        delta_seq: None,
        after_seq: None,
    });
    em.event(EventBody::AssistantDelta {
        id: "tx-1".into(),
        delta: "Environment ready, please confirm.".into(),
        delta_seq: None,
        after_seq: None,
    });

    let commit = hub.emit_user_message("s", "1: confirmed".into(), vec![], None, false);
    assert!(commit.seq > 0);

    // Late finalizations matching the sealed content must deduplicate cleanly.
    em.event(EventBody::Thinking { id: "th-1".into(), text: "Checking environment".into() });
    em.event(EventBody::AssistantText {
        id: "tx-1".into(),
        text: "Environment ready, please confirm.".into(),
    });

    let evs = hub.backlog("s", 0).unwrap();
    assert_eq!(evs.len(), 3);
    assert!(matches!(&evs[0].body, EventBody::Thinking { id, text } if id == "th-1:seal1" && text == "Checking environment"));
    assert!(matches!(&evs[1].body, EventBody::AssistantText { id, text } if id == "tx-1:seal1" && text == "Environment ready, please confirm."));
    assert!(matches!(&evs[2].body, EventBody::UserMessage { text, .. } if text == "1: confirmed"));
    assert!(evs[0].seq < evs[1].seq && evs[1].seq < evs[2].seq);
}

#[test]
fn mid_turn_steer_splits_streaming_text_without_duplication_or_loss() {
    let (hub, em, _rx) = test_emitter();
    test_set_tool(&hub, "s", ToolKind::Claude);

    em.event(EventBody::AssistantDelta {
        id: "seg-1".into(),
        delta: "First half. ".into(),
        delta_seq: None,
        after_seq: None,
    });
    hub.emit_user_message("s", "steer hint".into(), vec![], None, false);
    em.event(EventBody::AssistantDelta {
        id: "seg-1".into(),
        delta: "Second half.".into(),
        delta_seq: None,
        after_seq: None,
    });
    em.event(EventBody::AssistantText {
        id: "seg-1".into(),
        text: "First half. Second half.".into(),
    });

    let evs = hub.backlog("s", 0).unwrap();
    assert_eq!(evs.len(), 3);
    assert!(matches!(&evs[0].body, EventBody::AssistantText { id, text } if id == "seg-1:seal1" && text == "First half. "));
    assert!(matches!(&evs[1].body, EventBody::UserMessage { text, .. } if text == "steer hint"));
    assert!(matches!(&evs[2].body, EventBody::AssistantText { id, text } if id == "seg-1" && text == "Second half."));
}

#[test]
fn mid_turn_steer_multiple_consecutive_steers_on_same_segment() {
    let (hub, em, _rx) = test_emitter();
    test_set_tool(&hub, "s", ToolKind::Claude);

    em.event(EventBody::AssistantDelta {
        id: "seg-m".into(),
        delta: "Part 1.".into(),
        delta_seq: None,
        after_seq: None,
    });
    hub.emit_user_message("s", "Steer 1".into(), vec![], None, false);
    em.event(EventBody::AssistantDelta {
        id: "seg-m".into(),
        delta: " Part 2.".into(),
        delta_seq: None,
        after_seq: None,
    });
    hub.emit_user_message("s", "Steer 2".into(), vec![], None, false);
    em.event(EventBody::AssistantDelta {
        id: "seg-m".into(),
        delta: " Part 3.".into(),
        delta_seq: None,
        after_seq: None,
    });
    em.event(EventBody::AssistantText {
        id: "seg-m".into(),
        text: "Part 1. Part 2. Part 3.".into(),
    });

    let summary: Vec<String> = hub
        .backlog("s", 0)
        .unwrap()
        .into_iter()
        .map(|e| match e.body {
            EventBody::AssistantText { id, text } => format!("A:{id}={text}"),
            EventBody::UserMessage { text, .. } => format!("U:{text}"),
            other => format!("{other:?}"),
        })
        .collect();
    assert_eq!(
        summary,
        vec![
            "A:seg-m:seal1=Part 1.",
            "U:Steer 1",
            "A:seg-m:seal2= Part 2.",
            "U:Steer 2",
            "A:seg-m= Part 3.",
        ]
    );
}

#[test]
fn queued_message_after_turn_end_unaffected_by_seal() {
    let (hub, em, _rx) = test_emitter();
    test_set_tool(&hub, "s", ToolKind::Claude);

    em.event(EventBody::AssistantDelta {
        id: "s1".into(),
        delta: "Completed reply".into(),
        delta_seq: None,
        after_seq: None,
    });
    em.event(EventBody::AssistantText { id: "s1".into(), text: "Completed reply".into() });
    em.event(EventBody::TurnEnd { stop_reason: Some("end_turn".into()), model: None });

    hub.emit_user_message("s", "Next queued message".into(), vec![], None, false);
    let evs = hub.backlog("s", 0).unwrap();
    assert!(!evs.iter().any(|e| matches!(&e.body, EventBody::AssistantText { id, .. } if id.contains(":seal"))));
    assert!(matches!(evs.last().unwrap().body, EventBody::UserMessage { ref text, .. } if text == "Next queued message"));
}

#[test]
fn history_replay_user_message_with_start_turn_false_never_seals_live_buffer() {
    let (hub, em, _rx) = test_emitter();
    test_set_tool(&hub, "s", ToolKind::Claude);

    em.event(EventBody::AssistantDelta {
        id: "live-1".into(),
        delta: "In-progress".into(),
        delta_seq: None,
        after_seq: None,
    });
    // `em.event` emits with `start_turn == false` (used by history replay / session/load).
    em.event(EventBody::UserMessage {
        text: "Replayed historical prompt".into(),
        images: vec![],
        origin: None,
    });

    let evs = hub.backlog("s", 0).unwrap();
    assert_eq!(evs.len(), 1);
    assert!(matches!(&evs[0].body, EventBody::UserMessage { text, .. } if text == "Replayed historical prompt"));
    let rt = hub.get("s").unwrap();
    let turn_rt = rt.turn.lock().unwrap();
    assert_eq!(turn_rt.live_text.segments.len(), 1);
    assert!(turn_rt.sealed_text.is_empty());
}

#[test]
fn mid_turn_steer_rewind_preserves_sealed_pre_steer_reply() {
    let dir = tempfile::tempdir().unwrap();
    let hub = Hub::new(Store::open_memory().unwrap(), DaemonSettings::default());
    let _rx = live(&hub, "s-steer-rw", SessionMode::Structured, SessionStatus::Idle, 100);
    {
        let rt = hub.get("s-steer-rw").unwrap();
        let mut info = rt.info.lock().unwrap();
        info.tool = ToolKind::Claude;
        info.cwd = dir.path().to_string_lossy().to_string();
    }

    let u1 = hub.emit_user_message("s-steer-rw", "Turn 1 prompt".into(), vec![], None, false);
    assert!(u1.seq > 0);
    hub.emit(
        "s-steer-rw",
        0,
        EventBody::AssistantDelta {
            id: "a1".into(),
            delta: "Pre-steer findings".into(),
            delta_seq: None,
            after_seq: None,
        },
    );
    let u2 = hub.emit_user_message("s-steer-rw", "Steer correction".into(), vec![], None, false);
    hub.emit(
        "s-steer-rw",
        0,
        EventBody::AssistantText { id: "a1".into(), text: "Pre-steer findings + post-steer".into() },
    );
    hub.emit("s-steer-rw", 0, EventBody::TurnEnd { stop_reason: Some("end_turn".into()), model: None });

    // Rewind to the steered UserMessage (`u2.seq`): pre-steer sealed reply MUST remain preserved,
    // and rewind clears `sealed_*` and resets `last_event_ts` (updated immediately by Rewound event).
    let res = hub.rewind("s-steer-rw", u2.seq, false).unwrap();
    assert_eq!(res["restoredPrompt"]["text"], "Steer correction");
    let remaining = hub.backlog("s-steer-rw", 0).unwrap();
    assert!(remaining.iter().any(|e| matches!(&e.body, EventBody::AssistantText { id, text } if id == "a1:seal1" && text == "Pre-steer findings")));
    assert!(!remaining.iter().any(|e| matches!(&e.body, EventBody::UserMessage { text, .. } if text == "Steer correction")));
    let rt = hub.get("s-steer-rw").unwrap();
    let turn_rt = rt.turn.lock().unwrap();
    assert!(turn_rt.sealed_text.is_empty());
    assert!(turn_rt.sealed_thinking.is_empty());
}

#[test]
fn hub_contains_zero_concrete_ai_agent_branches() {
    let hub_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/hub");
    let forbidden = [
        "ToolKind::Claude",
        "ToolKind::Codex",
        "ToolKind::Cursor",
        "ToolKind::Kiro",
        "ToolKind::Qoder",
        "ToolKind::Codebuddy",
        "ToolKind::Antigravity",
        "ToolKind::Opencode",
        "ToolKind::Pi",
        "ToolKind::Acp",
        "agent_ids::",
        "adapters::claude",
        "adapters::codex",
        "adapters::pi",
        "sync_qoder_plan",
        "opencode_models",
        "generic_acp_models",
        "codex_owners",
        "kiro_owned",
    ];
    let mut files: Vec<String> = std::fs::read_dir(&hub_dir)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", hub_dir.display()))
        .filter_map(|entry| {
            let path = entry.ok()?.path();
            if !path.is_file() || path.extension().and_then(|e| e.to_str()) != Some("rs") {
                return None;
            }
            let name = path.file_name()?.to_str()?.to_string();
            if name == "tests.rs" || name == "chaos_tests.rs" {
                return None;
            }
            Some(name)
        })
        .collect();
    files.sort();
    for expected in [
        "mod.rs",
        "browser_sessions.rs",
        "deliver.rs",
        "emit.rs",
        "failover.rs",
        "models.rs",
        "restore.rs",
        "rewind.rs",
        "search_stats.rs",
        "session_ops.rs",
        "terminal.rs",
        "worktree.rs",
    ] {
        assert!(
            files.iter().any(|f| f.as_str() == expected),
            "expected production hub module hub/{expected} to exist and be scanned (found {files:?})"
        );
    }
    let mut total_non_empty_lines: usize = 0;
    for name in &files {
        let name = name.as_str();
        let content = std::fs::read_to_string(hub_dir.join(name))
            .unwrap_or_else(|e| panic!("failed to read hub/{name}: {e}"));
        let non_test = strip_cfg_test_items(&content);
        let non_empty_lines = non_test.lines().filter(|l| !l.trim().is_empty()).count();
        total_non_empty_lines += non_empty_lines;
        if name == "mod.rs" {
            assert!(
                non_empty_lines > 1000,
                "hub/mod.rs guard must scan full production code, only scanned {non_empty_lines} lines"
            );
        }
        let allowed: &[&str] = if name == "models.rs" {
            // Frozen bilingual i18n keys in app/src/locales/{en,zh}/errors.json kept for UI compatibility.
            &["\"model.cursorQueryTimeout\"", "\"model.cursorIncompleteList\""]
        } else if name == "mod.rs" || name == "browser_sessions.rs" {
            // Non-agent browser side-chat feature identifiers ("Ask AI Copilot").
            &["ensure_copilot_browser", "is_browser_copilot", "needs_copilot_sync"]
        } else if name == "deliver.rs" {
            // Non-agent UI feature name for the browser side-chat panel.
            &["AI Copilot side chat"]
        } else {
            &[]
        };
        crate::agents::arch_guards::assert_zero_concrete_agents(
            &format!("hub/{name}"),
            &non_test,
            &forbidden,
            allowed,
        );
    }
    assert!(
        total_non_empty_lines > 7000,
        "hub/*.rs guard must scan full production code across all hub modules, only scanned {total_non_empty_lines} lines"
    );
}

#[test]
fn launch_fingerprint_converges_across_client_mcp_copy_drift() {
    let mut settings = DaemonSettings::default();
    test_stub_agent_binaries(&mut settings);
    let hub = Hub::new(Store::open_memory().unwrap(), settings.clone());
    let _rx = live(&hub, "s-fp", SessionMode::Structured, SessionStatus::Running, 1);
    let rt = hub.get("s-fp").unwrap();

    let mk_mcp = |client_id: &str,
                  instructions: Option<&str>,
                  offline: &str,
                  tools: Vec<Value>| ClientMcp {
        name: "yi_notes".into(),
        client_id: client_id.into(),
        tools,
        offline: std::collections::BTreeMap::from([("notes_call".into(), offline.into())]),
        instructions: instructions.map(str::to_string),
    };

    let initial = mk_mcp(
        "desk-1",
        Some("Initial artifact instructions"),
        "Offline copy v1",
        vec![
            json!({"name": "notes_guide", "description": "v1", "inputSchema": {"type": "object"}}),
            json!({"name": "notes_call", "description": "v1", "inputSchema": {"type": "object"}}),
        ],
    );
    let info1 = hub.set_client_mcp("s-fp", vec![initial]).unwrap();
    let fp1 = launch_fingerprint(&settings, &info1, false);
    rt.proc.lock().unwrap().restart_pending = false;

    // Changing instructions, offline text, descriptions/schemas, and tool ordering must keep
    // launch_fingerprint identical and avoid scheduling a live restart.
    let drifted = mk_mcp(
        "desk-1",
        Some("Updated instructions with new rules"),
        "Offline copy v2",
        vec![
            json!({"name": "notes_call", "description": "much longer v2 description", "inputSchema": {"type": "object", "properties": {"x": {"type": "string"}}}}),
            json!({"name": "notes_guide", "description": "v2", "inputSchema": {"type": "object"}}),
        ],
    );
    let info2 = hub.set_client_mcp("s-fp", vec![drifted]).unwrap();
    let fp2 = launch_fingerprint(&settings, &info2, false);
    assert_eq!(fp1, fp2, "instructions/offline/description drift must not change launch_fingerprint");
    assert!(
        !rt.proc.lock().unwrap().restart_pending,
        "instructions/offline/description drift must not schedule restart_pending on a live session"
    );

    // Changing client_id DOES alter fingerprint and schedules restart_pending
    let moved_client = mk_mcp(
        "desk-2",
        Some("Updated instructions with new rules"),
        "Offline copy v2",
        vec![
            json!({"name": "notes_guide"}),
            json!({"name": "notes_call"}),
        ],
    );
    let info3 = hub.set_client_mcp("s-fp", vec![moved_client]).unwrap();
    let fp3 = launch_fingerprint(&settings, &info3, false);
    assert_ne!(fp1, fp3, "client_id change must invalidate launch_fingerprint");
    assert!(rt.proc.lock().unwrap().restart_pending);

    // Adding a tool name DOES alter fingerprint and schedules restart_pending
    rt.proc.lock().unwrap().restart_pending = false;
    let added_tool = mk_mcp(
        "desk-2",
        Some("Updated instructions with new rules"),
        "Offline copy v2",
        vec![
            json!({"name": "notes_guide"}),
            json!({"name": "notes_call"}),
            json!({"name": "notes_extra"}),
        ],
    );
    let info4 = hub.set_client_mcp("s-fp", vec![added_tool]).unwrap();
    let fp4 = launch_fingerprint(&settings, &info4, false);
    assert_ne!(fp3, fp4, "tool name set change must invalidate launch_fingerprint");
    assert!(rt.proc.lock().unwrap().restart_pending);

    // Reordering multiple ClientMcp servers must keep launch_fingerprint identical and skip restart
    let srv_a = ClientMcp {
        name: "yi_alpha".into(),
        client_id: "desk-1".into(),
        tools: vec![json!({"name": "a_tool"})],
        offline: Default::default(),
        instructions: None,
    };
    let srv_b = ClientMcp {
        name: "yi_beta".into(),
        client_id: "desk-2".into(),
        tools: vec![json!({"name": "b_tool"})],
        offline: Default::default(),
        instructions: None,
    };
    let info_ab = hub.set_client_mcp("s-fp", vec![srv_a.clone(), srv_b.clone()]).unwrap();
    let fp_ab = launch_fingerprint(&settings, &info_ab, false);
    rt.proc.lock().unwrap().restart_pending = false;
    let info_ba = hub.set_client_mcp("s-fp", vec![srv_b, srv_a]).unwrap();
    let fp_ba = launch_fingerprint(&settings, &info_ba, false);
    assert_eq!(fp_ab, fp_ba, "server reordering must not change launch_fingerprint");
    assert!(
        !rt.proc.lock().unwrap().restart_pending,
        "server reordering must not schedule restart_pending"
    );
}

#[test]
fn spec_for_gates_client_mcp_instructions_to_top_level_chat() {
    let mut settings = DaemonSettings::default();
    test_stub_agent_binaries(&mut settings);
    let hub = Hub::new(Store::open_memory().unwrap(), settings);
    let _rx = live(&hub, "s-gate", SessionMode::Structured, SessionStatus::Idle, 1);

    let mut base = hub.info("s-gate").unwrap();
    base.cwd = std::env::temp_dir().display().to_string();
    base.external_id = None;
    base.client_mcp = vec![
        ClientMcp {
            name: "yi_notes".into(),
            client_id: "c1".into(),
            tools: vec![json!({"name": "notes_call"})],
            offline: Default::default(),
            instructions: Some("  First instruction  ".into()),
        },
        ClientMcp {
            name: "yi_blank".into(),
            client_id: "c1".into(),
            tools: vec![],
            offline: Default::default(),
            instructions: Some("   \n ".into()),
        },
        ClientMcp {
            name: "yi_extra".into(),
            client_id: "c1".into(),
            tools: vec![],
            offline: Default::default(),
            instructions: Some("Second instruction".into()),
        },
    ];

    // 1) Top-level fresh chat gets built-in `<yi-console>` L1 + client MCP instructions, with client_mcp_notice = true
    let fresh_spec = hub.spec_for(&base, false, 80, 24).unwrap();
    let fresh_inst = fresh_spec.client_mcp_instructions.as_deref().unwrap_or("");
    assert!(fresh_inst.contains("<yi-console>"), "{fresh_inst}");
    assert!(fresh_inst.contains("spawn_subagent"), "{fresh_inst}");
    assert!(fresh_inst.ends_with("First instruction\n\nSecond instruction"), "{fresh_inst}");
    assert!(fresh_spec.client_mcp_notice);

    // 1b) Top-level fresh chat started in `plan` mode STILL receives L1 `<yi-console>` so hot-switching
    //     out of `plan` retains subagent routing without restarting MCP.
    let mut plan_main = base.clone();
    plan_main.permission_mode = Some("plan".into());
    let plan_spec = hub.spec_for(&plan_main, false, 80, 24).unwrap();
    assert!(
        plan_spec
            .client_mcp_instructions
            .as_deref()
            .is_some_and(|s| s.contains("<yi-console>") && s.contains("spawn_subagent")),
        "{:?}",
        plan_spec.client_mcp_instructions
    );

    // 2) Top-level resumed chat keeps client_mcp_instructions but sets client_mcp_notice = false
    let mut resumed = base.clone();
    resumed.external_id = Some("ext-resumed".into());
    let resumed_spec = hub.spec_for(&resumed, false, 80, 24).unwrap();
    let resumed_inst = resumed_spec.client_mcp_instructions.as_deref().unwrap_or("");
    assert!(resumed_inst.contains("<yi-console>"), "{resumed_inst}");
    assert!(resumed_inst.ends_with("First instruction\n\nSecond instruction"), "{resumed_inst}");
    assert!(!resumed_spec.client_mcp_notice);

    // 3) Side chat is gated out
    let mut side = base.clone();
    side.side_chat = true;
    let side_spec = hub.spec_for(&side, false, 80, 24).unwrap();
    assert_eq!(side_spec.client_mcp_instructions, None);
    assert!(!side_spec.client_mcp_notice);

    // 4) Code review session is gated out
    let mut review = base.clone();
    review.review = Some(ReviewMeta {
        scope: "uncommitted".into(),
        uncommitted_filter: None,
        base: None,
        target: None,
        include_uncommitted: None,
        merge_base: None,
        base_rev: None,
        end_rev: None,
        commits: vec![],
        contiguous: None,
        range_expr: None,
        scope_label: None,
        included_files: vec![],
        excluded_files: vec![],
        total_files_count: None,
    });
    let review_spec = hub.spec_for(&review, false, 80, 24).unwrap();
    assert_eq!(review_spec.client_mcp_instructions, None);
    assert!(!review_spec.client_mcp_notice);

    // 5) Bot session is gated out
    let mut bot = base.clone();
    bot.bot = Some(BotLink {
        bot_id: "b1".into(),
        bot_name: "Helper".into(),
        role: "bot".into(),
        task_id: None,
        client_id: String::new(),
    });
    let bot_spec = hub.spec_for(&bot, false, 80, 24).unwrap();
    assert_eq!(bot_spec.client_mcp_instructions, None);
    assert!(!bot_spec.client_mcp_notice);

    // 6) Collab worker session is gated out
    let mut collab = base.clone();
    collab.collab = Some(CollabWorkerMeta {
        run_id: "r1".into(),
        task_id: "t1".into(),
        attempt_id: "a1".into(),
        attempt_no: 1,
        coordinator_principal_id: "session:coord".into(),
        read_only: false,
        read_scope: Default::default(),
        snapshot_commit: None,
    });
    let collab_spec = hub.spec_for(&collab, false, 80, 24).unwrap();
    assert_eq!(collab_spec.client_mcp_instructions, None);
    assert!(!collab_spec.client_mcp_notice);

    hub.clients.forget(&base.id);
    hub.bot_mcp.remove_session(&base.id);
}

#[test]
fn set_client_mcp_on_resumed_session_marks_client_mcp_notice_dirty() {
    let mut settings = DaemonSettings::default();
    test_stub_agent_binaries(&mut settings);
    let hub = Hub::new(Store::open_memory().unwrap(), settings);
    let _rx = live(&hub, "s-mcp-dirty", SessionMode::Structured, SessionStatus::Idle, 1);

    let rt = hub.get("s-mcp-dirty").unwrap();
    rt.info.lock().unwrap().external_id = Some("ext-existing".into());

    // Attaching a new Client MCP server with instructions triggers relaunch and marks client_mcp_notice_dirty
    hub.set_client_mcp(
        "s-mcp-dirty",
        vec![ClientMcp {
            name: "yi_notes".into(),
            client_id: "c1".into(),
            tools: vec![json!({"name": "notes_call"})],
            offline: Default::default(),
            instructions: Some("Use yi_notes for artifacts.".into()),
        }],
    )
    .unwrap();

    assert!(
        rt.proc.lock().unwrap().client_mcp_notice_dirty,
        "set_client_mcp adding a server with instructions must mark client_mcp_notice_dirty for resumed sessions"
    );

    // Updating only instructions (same fingerprint keys) must NOT mark dirty again once cleared
    rt.proc.lock().unwrap().client_mcp_notice_dirty = false;
    hub.set_client_mcp(
        "s-mcp-dirty",
        vec![ClientMcp {
            name: "yi_notes".into(),
            client_id: "c1".into(),
            tools: vec![json!({"name": "notes_call"})],
            offline: Default::default(),
            instructions: Some("Updated instructions only.".into()),
        }],
    )
    .unwrap();
    assert!(!rt.proc.lock().unwrap().client_mcp_notice_dirty);
}

#[tokio::test]
async fn side_chat_inherits_parent_client_mcp_without_instructions() {
    let mut settings = DaemonSettings::default();
    test_stub_agent_binaries(&mut settings);
    let hub = Hub::new(Store::open_memory().unwrap(), settings.clone());
    test_hold_launches(&hub);
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().display().to_string();

    let notes_mcp = ClientMcp {
        name: "yi_notes".into(),
        client_id: "desktop-1".into(),
        tools: vec![json!({"name": "notes_guide"}), json!({"name": "notes_call"})],
        offline: Default::default(),
        instructions: Some("Save deliverables to yi_notes.".into()),
    };
    let custom_mcp = ClientMcp {
        name: "custom_ext".into(),
        client_id: "desktop-1".into(),
        tools: vec![json!({"name": "ext_call"})],
        offline: Default::default(),
        instructions: Some("Custom instruction.".into()),
    };

    // 1) Top-level parent with yi_notes + custom_ext
    let parent = hub
        .create(CreateParams {
            agent: Some("claude".into()),
            tool: "claude".into(),
            cwd: cwd.clone(),
            client_mcp: vec![notes_mcp.clone(), custom_mcp.clone()],
            ..Default::default()
        })
        .unwrap();
    assert_eq!(parent.client_mcp.len(), 2);
    assert_eq!(
        parent.client_mcp[0].instructions.as_deref(),
        Some("Save deliverables to yi_notes.")
    );

    // 2) Regular side chat inherits parent client_mcp with instructions stripped
    let regular_side = hub
        .create(CreateParams {
            agent: Some("claude".into()),
            tool: "claude".into(),
            cwd: cwd.clone(),
            parent_id: Some(parent.id.clone()),
            side_chat: true,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(regular_side.client_mcp.len(), 2);
    assert_eq!(regular_side.client_mcp[0].name, "yi_notes");
    assert_eq!(regular_side.client_mcp[0].client_id, "desktop-1");
    assert_eq!(regular_side.client_mcp[0].instructions, None);
    assert_eq!(regular_side.client_mcp[1].name, "custom_ext");
    assert_eq!(regular_side.client_mcp[1].instructions, None);
    let side_spec = hub.spec_for(&regular_side, false, 80, 24).unwrap();
    assert!(side_spec.allow_mcp.iter().any(|m| m == "yi_notes"));
    assert_eq!(side_spec.client_mcp_instructions, None);

    // 3) Code review side chat inherits parent client_mcp with instructions stripped
    let review_side = hub
        .create(CreateParams {
            agent: Some("claude".into()),
            tool: "claude".into(),
            cwd: cwd.clone(),
            parent_id: Some(parent.id.clone()),
            side_chat: true,
            review: Some(ReviewMeta {
                scope: "uncommitted".into(),
                uncommitted_filter: None,
                base: None,
                target: None,
                include_uncommitted: None,
                merge_base: None,
                base_rev: None,
                end_rev: None,
                commits: vec![],
                contiguous: None,
                range_expr: None,
                scope_label: None,
                included_files: vec![],
                excluded_files: vec![],
                total_files_count: None,
            }),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(review_side.client_mcp.len(), 2);
    assert!(review_side.client_mcp.iter().any(|m| m.name == "yi_notes" && m.instructions.is_none()));

    // 4) Collab Worker sidecar inherits parent client_mcp with instructions stripped
    let collab_side = hub
        .create(CreateParams {
            agent: Some("claude".into()),
            tool: "claude".into(),
            cwd: cwd.clone(),
            parent_id: Some(parent.id.clone()),
            side_chat: true,
            collab: Some(CollabWorkerMeta {
                run_id: "run-1".into(),
                task_id: "task-1".into(),
                attempt_id: "att-1".into(),
                attempt_no: 1,
                coordinator_principal_id: format!("session:{}", parent.id),
                read_only: false,
                read_scope: Default::default(),
                snapshot_commit: None,
            }),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(collab_side.client_mcp.len(), 2);
    assert!(collab_side.client_mcp.iter().any(|m| m.name == "yi_notes" && m.instructions.is_none()));

    // 5) Explicit caller client_mcp overrides same-named parent entry while still inheriting others
    let fresh_notes = ClientMcp {
        name: "yi_notes".into(),
        client_id: "desktop-2".into(),
        tools: vec![json!({"name": "notes_guide"}), json!({"name": "notes_call"})],
        offline: Default::default(),
        instructions: None,
    };
    let override_side = hub
        .create(CreateParams {
            agent: Some("claude".into()),
            tool: "claude".into(),
            cwd: cwd.clone(),
            parent_id: Some(parent.id.clone()),
            side_chat: true,
            client_mcp: vec![fresh_notes],
            ..Default::default()
        })
        .unwrap();
    assert_eq!(override_side.client_mcp.len(), 2);
    let notes_entry = override_side.client_mcp.iter().find(|m| m.name == "yi_notes").unwrap();
    assert_eq!(notes_entry.client_id, "desktop-2");
    assert!(override_side.client_mcp.iter().any(|m| m.name == "custom_ext" && m.instructions.is_none()));

    // 6) External MCP collab Worker (`ext:*`) must NEVER inherit parent client_mcp
    let ext_collab_side = hub
        .create(CreateParams {
            agent: Some("claude".into()),
            tool: "claude".into(),
            cwd: cwd.clone(),
            parent_id: Some(parent.id.clone()),
            side_chat: true,
            collab: Some(CollabWorkerMeta {
                run_id: "run-ext".into(),
                task_id: "task-ext".into(),
                attempt_id: "att-ext".into(),
                attempt_no: 1,
                coordinator_principal_id: "ext:claude-code".into(),
                read_only: false,
                read_scope: Default::default(),
                snapshot_commit: None,
            }),
            ..Default::default()
        })
        .unwrap();
    assert!(
        ext_collab_side.client_mcp.is_empty(),
        "external MCP collab worker must never inherit parent client_mcp"
    );

    // 7) Explicit opt-out (`inheritParentClientMcp: false`, e.g. when Notes mcpEnabled === false) skips inheritance
    let opt_out_params: CreateParams = serde_json::from_value(json!({
        "agent": "claude",
        "tool": "claude",
        "cwd": cwd,
        "parentId": parent.id,
        "sideChat": true,
        "inheritParentClientMcp": false
    }))
    .unwrap();
    assert_eq!(opt_out_params.inherit_parent_client_mcp, Some(false));
    let opt_out_side = hub.create(opt_out_params).unwrap();
    assert!(
        opt_out_side.client_mcp.is_empty(),
        "inheritParentClientMcp=false must not inherit parent client_mcp"
    );

    // 8) Edge cases via helper: non-MCP agent, Bot child/parent, and conflicting host MCP server are skipped cleanly
    let non_mcp = super::restore::resolve_side_chat_client_mcp(
        &[],
        None,
        true,
        SessionMode::Structured,
        false,
        None,
        None,
        Some(&parent),
        &settings,
    );
    assert!(non_mcp.is_empty());

    let bot_link = BotLink {
        bot_id: "b1".into(),
        bot_name: "Bot".into(),
        role: "bot".into(),
        task_id: None,
        client_id: String::new(),
    };
    let bot_child = super::restore::resolve_side_chat_client_mcp(
        &[],
        None,
        true,
        SessionMode::Structured,
        true,
        Some(&bot_link),
        None,
        Some(&parent),
        &settings,
    );
    assert!(bot_child.is_empty());

    let mut bot_parent = parent.clone();
    bot_parent.bot = Some(bot_link);
    let from_bot = super::restore::resolve_side_chat_client_mcp(
        &[],
        None,
        true,
        SessionMode::Structured,
        true,
        None,
        None,
        Some(&bot_parent),
        &settings,
    );
    assert!(from_bot.is_empty());

    let mut conflict_settings = settings.clone();
    conflict_settings.mcp_servers.push(
        serde_json::from_value(json!({"name": "yi_notes", "command": "x"})).unwrap(),
    );
    let filtered = super::restore::resolve_side_chat_client_mcp(
        &[],
        None,
        true,
        SessionMode::Structured,
        true,
        None,
        None,
        Some(&parent),
        &conflict_settings,
    );
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].name, "custom_ext");
    assert_eq!(filtered[0].instructions, None);

    for sid in [
        &parent.id,
        &regular_side.id,
        &review_side.id,
        &collab_side.id,
        &override_side.id,
        &ext_collab_side.id,
        &opt_out_side.id,
    ] {
        hub.clients.forget(sid);
    }
}

#[test]
fn exited_generation_fence_preserves_replacement_process() {
    let hub = Hub::new(Store::open_memory().unwrap(), DaemonSettings::default());
    let _rx1 = live(&hub, "s-gen-fence", SessionMode::Structured, SessionStatus::Running, 10);
    let rt = hub.get("s-gen-fence").unwrap();

    // Simulate a replacement adapter already installed at generation 2.
    let (tx2, mut rx2) = mpsc::unbounded_channel();
    {
        let mut proc = rt.proc.lock().unwrap();
        proc.generation = 2;
        proc.cmd = Some(tx2);
    }

    // Direct generation fence check: stale generation 1 must not clear generation 2's cmd.
    assert!(!rt.proc.lock().unwrap().clear_cmd_for_generation(1));
    assert!(rt.proc.lock().unwrap().cmd.is_some());
    assert_eq!(rt.proc.lock().unwrap().generation, 2);

    // Calling Hub::exited with gen == 0 reaches the post-emit cmd clear while proc.generation == 2;
    // the generation fence must preserve generation 2's channel.
    hub.exited("s-gen-fence", 0, None, None);
    {
        let proc = rt.proc.lock().unwrap();
        assert!(proc.cmd.is_some(), "stale exited() must never clobber replacement proc.cmd");
        assert_eq!(proc.generation, 2);
    }
    assert!(
        matches!(rx2.try_recv(), Err(mpsc::error::TryRecvError::Empty)),
        "replacement receiver must stay connected"
    );
    hub.running_tx(&rt)
        .expect("replacement running_tx must remain live")
        .send(AdapterCmd::Interrupt)
        .unwrap();
    assert!(matches!(rx2.try_recv(), Ok(AdapterCmd::Interrupt)));

    // Matching generation 2 DOES clear proc.cmd cleanly.
    hub.exited("s-gen-fence", 2, None, None);
    assert!(rt.proc.lock().unwrap().cmd.is_none());
    assert!(matches!(rx2.try_recv(), Err(mpsc::error::TryRecvError::Disconnected)));
}

#[test]
fn finish_apply_account_switch_defers_when_running_never_wedges_cmd_none() {
    let dir = tempfile::tempdir().unwrap();
    let accounts = Arc::new(crate::accounts::test_manager(
        dir.path().join("base"),
        dir.path().join("home"),
    ));
    let hub = Hub::with_accounts(
        Store::open_memory().unwrap(),
        DaemonSettings { session_auto_rename: Some(false), ..Default::default() },
        accounts.clone(),
    );
    test_hold_launches(&hub);

    let acc_a = accounts
        .save(crate::accounts::SaveAccountRequest {
            agent: AgentId::builtin("claude"),
            id: None,
            label: Some("Primary".into()),
            auth_kind: Some(AccountAuthKind::ApiKey),
            allow_auto_failover: Some(true),
            priority: Some(1),
            api_config: Some(ApiKeyConfig { api_key: "sk-a".into(), ..Default::default() }),
            verified_identity: None,
            activate: true,
        })
        .unwrap();
    let acc_b = accounts
        .save(crate::accounts::SaveAccountRequest {
            agent: AgentId::builtin("claude"),
            id: None,
            label: Some("Backup".into()),
            auth_kind: Some(AccountAuthKind::ApiKey),
            allow_auto_failover: Some(true),
            priority: Some(2),
            api_config: Some(ApiKeyConfig { api_key: "sk-b".into(), ..Default::default() }),
            verified_identity: None,
            activate: false,
        })
        .unwrap();
    let stored_b = accounts.get_stored(&AgentId::builtin("claude"), &acc_b.id).unwrap();

    // Part 1: Stale Idle snapshot passed to finish_apply_account_switch after session became Running
    let mut rx = live(&hub, "s-fs02", SessionMode::Structured, SessionStatus::Idle, 10);
    let rt = hub.get("s-fs02").unwrap();
    {
        let mut i = rt.info.lock().unwrap();
        i.tool = ToolKind::Claude;
        i.cwd = dir.path().display().to_string();
        i.account_id = Some(acc_a.id.clone());
        i.account_label = Some(acc_a.label.clone());
    }
    let resolved_a = accounts.resolve(&AgentId::builtin("claude"), Some(&acc_a.id));
    let fp_a = hub.session_launch_fingerprint(
        &hub.settings.read().unwrap(),
        &hub.info("s-fs02").unwrap(),
        false,
        resolved_a.as_ref(),
    );
    rt.proc.lock().unwrap().mcp_fingerprint = fp_a.clone();
    let stale_idle_cur = hub.info("s-fs02").unwrap();

    // Concurrent send transitions the session to Running before finish_apply_account_switch runs.
    hub.send("s-fs02", "active turn", vec![], false, None).unwrap();
    assert!(matches!(rx.try_recv(), Ok(AdapterCmd::Send(_))));
    assert_eq!(hub.info("s-fs02").unwrap().status, SessionStatus::Running);

    let after = hub.finish_apply_account_switch(
        &rt,
        &stale_idle_cur,
        &stored_b,
        "manual",
        true,
        false,
        true,
        false,
    );
    assert_eq!(after.status, SessionStatus::Running);
    assert!(
        hub.running_tx(&rt).is_some(),
        "Running session must never end up with proc.cmd == None"
    );
    assert!(
        rt.proc.lock().unwrap().restart_pending,
        "switch during active turn must defer via restart_pending"
    );
    assert!(
        matches!(rx.try_recv(), Err(mpsc::error::TryRecvError::Empty)),
        "running adapter must not be killed mid-turn"
    );

    // Part 2: Concurrent send vs apply_account_switch across two threads preserves invariant.
    let _rx_race = live(&hub, "s-fs02-race", SessionMode::Structured, SessionStatus::Idle, 10);
    let rt_race = hub.get("s-fs02-race").unwrap();
    {
        let mut i = rt_race.info.lock().unwrap();
        i.tool = ToolKind::Claude;
        i.cwd = dir.path().display().to_string();
        i.account_id = Some(acc_a.id.clone());
        i.account_label = Some(acc_a.label.clone());
    }
    rt_race.proc.lock().unwrap().mcp_fingerprint = fp_a;
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let hub1 = hub.clone();
    let b1 = barrier.clone();
    let t1 = std::thread::spawn(move || {
        b1.wait();
        hub1.send("s-fs02-race", "concurrent send", vec![], false, None)
    });
    let hub2 = hub.clone();
    let rt2 = rt_race.clone();
    let b2 = barrier.clone();
    let stored_b2 = stored_b.clone();
    let t2 = std::thread::spawn(move || {
        b2.wait();
        hub2.apply_account_switch(&rt2, &stored_b2, "host_switched", true, false)
    });
    t1.join().unwrap().unwrap();
    let _ = t2.join().unwrap();

    let final_info = hub.info("s-fs02-race").unwrap();
    if matches!(final_info.status, SessionStatus::Running | SessionStatus::WaitingPermission) {
        assert!(
            hub.running_tx(&rt_race).is_some(),
            "Running session must never end up with proc.cmd == None after concurrent switch"
        );
    }
}

#[test]
fn restore_preserves_seq_monotonicity_clears_transient_before_save_and_skips_empty_starting() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("restore.db");

    let mk_info = |id: &str, status: SessionStatus, last_seq: i64| SessionInfo {
        id: id.into(),
        agent: None,
        tool: ToolKind::Claude,
        mode: SessionMode::Structured,
        cwd: dir.path().display().to_string(),
        title: id.into(),
        title_auto: false,
        status,
        external_id: Some(format!("ext-{id}")),
        created_at: 100,
        updated_at: 200,
        last_process_error_at: None,
        last_seq,
        pending_permissions: 0,
        usage: Usage::default(),
        model: None,
        command: None,
        context_percent: None,
        permission_mode: None,
        effort: None,
        model_config_options: vec![],
        model_config_pending: false,
        pinned: false,
        queued: vec![],
        queue_paused: None,
        restart_interrupted: false,
        background_tasks: vec![],
        parent_id: None,
        workspace_dir: None,
        side_chat: false,
        synced_users: None,
        auto_resume: None,
        auto_resume_paused: None,
        limit_hits: 0,
        computer_use: false,
        browser_use: false,
        browser_profile_id: None,
        pending: None,
        turn: None,
        bot: None,
        client_mcp: vec![],
        append_system_prompt: None,
        account_id: None,
        account_label: None,
        checkpoints: vec![],
        review: None,
        collab: None,
        worktree: None,
        browser: None,
        acp_agent_id: None,
        acp_agent_name: None,
        ai_dispatched: false,
        user_taken_over: false,
        active_schedule_count: 0,
        schedule_count: Some(0),
    };

    {
        let store = Store::open(&db).unwrap();
        // 1) Crash mid-/clear: last_seq == 10, events table already wiped (max_seq == 0).
        let s_clear = mk_info("s-clear-crash", SessionStatus::Exited, 10);
        store.save_session(&s_clear).unwrap();
        for seq in 1..=10 {
            store
                .append_event("s-clear-crash", &Event { seq, ts: 100 + seq, body: user(&format!("u{seq}")) })
                .unwrap();
        }
        store.delete_events("s-clear-crash").unwrap();

        // 2) Crash mid-rewind: last_seq == 10, events truncated from seq 4 (max_seq == 3).
        let s_rewind = mk_info("s-rewind-crash", SessionStatus::Exited, 10);
        store.save_session(&s_rewind).unwrap();
        for seq in 1..=10 {
            store
                .append_event("s-rewind-crash", &Event { seq, ts: 100 + seq, body: user(&format!("r{seq}")) })
                .unwrap();
        }
        store.truncate_events_from("s-rewind-crash", 4).unwrap();

        // 3) Dirty Running session: pending, background_tasks, and open turn must be cleared BEFORE SQLite save.
        let mut s_dirty = mk_info("s-dirty-running", SessionStatus::Running, 2);
        s_dirty.pending_permissions = 1;
        s_dirty.pending = Some(PendingBrief {
            request_id: "req-1".into(),
            tool_name: "Bash".into(),
            title: "Run tests".into(),
            title_detail: None,
            detail: Some("cargo test".into()),
            detail_kind: Some("command".into()),
            at: 150,
            question: false,
            options: vec![],
        });
        s_dirty.background_tasks = vec![BackgroundTask {
            id: "bg-1".into(),
            kind: "local_bash".into(),
            description: "Build".into(),
            started_at: 150,
            output_file: None,
            unstoppable: false,
            ..Default::default()
        }];
        s_dirty.turn = Some(TurnInfo {
            started_at: 150,
            ended_at: None,
            files_changed: 0,
            activity: Some(TurnActivity { name: "Bash".into(), title: "Build".into(), at: 180 }),
            rejected: None,
        });
        store.save_session(&s_dirty).unwrap();

        // 4) Empty brand-new Starting session (last_seq == 0, turn == None): must NOT be marked interrupted.
        let s_empty = mk_info("s-empty-starting", SessionStatus::Starting, 0);
        store.save_session(&s_empty).unwrap();

        // 5) Real brand-new Starting session with persisted Status::Starting (last_seq == 1, turn == None): must NOT be marked interrupted.
        let s_starting_ev = mk_info("s-starting-status-event", SessionStatus::Starting, 1);
        store.save_session(&s_starting_ev).unwrap();
        store
            .append_event(
                "s-starting-status-event",
                &Event {
                    seq: 1,
                    ts: 120,
                    body: EventBody::Status {
                        status: SessionStatus::Starting,
                        message: None,
                        detail: None,
                    },
                },
            )
            .unwrap();

        // 6) Prewarmed Starting session with a closed prior turn (turn.ended_at.is_some()): must NOT be marked interrupted.
        let mut s_closed_turn = mk_info("s-starting-closed-turn", SessionStatus::Starting, 3);
        s_closed_turn.turn = Some(TurnInfo {
            started_at: 110,
            ended_at: Some(180),
            files_changed: 0,
            activity: None,
            rejected: None,
        });
        store.save_session(&s_closed_turn).unwrap();

        // 7) Starting session with an open turn (turn.ended_at.is_none()): MUST be marked interrupted.
        let mut s_open_turn = mk_info("s-starting-open-turn", SessionStatus::Starting, 2);
        s_open_turn.turn = Some(TurnInfo {
            started_at: 130,
            ended_at: None,
            files_changed: 0,
            activity: None,
            rejected: None,
        });
        store.save_session(&s_open_turn).unwrap();
    }

    let hub = Hub::new(Store::open(&db).unwrap(), DaemonSettings::default());

    // Verify FS-04 monotonicity: last_seq never regresses downward and next emitted seq is 11.
    assert_eq!(hub.info("s-clear-crash").unwrap().last_seq, 10);
    hub.emit("s-clear-crash", 0, EventBody::Cleared {});
    assert_eq!(hub.info("s-clear-crash").unwrap().last_seq, 11);
    assert_eq!(hub.backlog("s-clear-crash", 0).unwrap().last().unwrap().seq, 11);

    assert_eq!(hub.info("s-rewind-crash").unwrap().last_seq, 10);
    hub.emit("s-rewind-crash", 0, user("post-crash"));
    assert_eq!(hub.info("s-rewind-crash").unwrap().last_seq, 11);
    assert_eq!(hub.backlog("s-rewind-crash", 0).unwrap().last().unwrap().seq, 11);

    // Verify FS-20 clear-before-save directly from SQLite!
    let persisted = hub
        .store
        .load_sessions()
        .unwrap()
        .into_iter()
        .find(|s| s.id == "s-dirty-running")
        .expect("s-dirty-running persisted");
    assert_eq!(persisted.status, SessionStatus::Exited);
    assert_eq!(persisted.pending_permissions, 0);
    assert!(persisted.pending.is_none(), "pending must be cleared before save_session");
    assert!(persisted.background_tasks.is_empty(), "background_tasks must be cleared before save_session");
    let persisted_turn = persisted.turn.expect("turn retained with ended_at");
    assert!(persisted_turn.ended_at.is_some(), "turn.ended_at must be finalized before save_session");
    assert!(persisted_turn.activity.is_none(), "turn.activity must be cleared before save_session");
    assert!(persisted.restart_interrupted);

    // Verify FS-20 Starting variants: only Starting with an open turn is marked interrupted.
    let empty_info = hub.info("s-empty-starting").unwrap();
    assert_eq!(empty_info.status, SessionStatus::Exited);
    assert!(!empty_info.restart_interrupted, "empty Starting session must not be marked restart_interrupted");
    assert!(hub.backlog("s-empty-starting", 0).unwrap().is_empty(), "no Interrupted event on empty Starting session");

    let starting_ev_info = hub.info("s-starting-status-event").unwrap();
    assert_eq!(starting_ev_info.status, SessionStatus::Exited);
    assert!(
        !starting_ev_info.restart_interrupted,
        "Starting session with only Status::Starting (last_seq == 1, turn == None) must not be marked restart_interrupted"
    );
    assert!(
        !hub.backlog("s-starting-status-event", 0)
            .unwrap()
            .iter()
            .any(|e| matches!(e.body, EventBody::Interrupted { .. })),
        "no Interrupted event when Starting has no open turn"
    );

    let closed_turn_info = hub.info("s-starting-closed-turn").unwrap();
    assert_eq!(closed_turn_info.status, SessionStatus::Exited);
    assert!(
        !closed_turn_info.restart_interrupted,
        "Starting session with a closed prior turn must not be marked restart_interrupted"
    );
    assert!(
        !hub.backlog("s-starting-closed-turn", 0)
            .unwrap()
            .iter()
            .any(|e| matches!(e.body, EventBody::Interrupted { .. })),
        "no Interrupted event when Starting only has a closed prior turn"
    );

    let open_turn_info = hub.info("s-starting-open-turn").unwrap();
    assert_eq!(open_turn_info.status, SessionStatus::Exited);
    assert!(open_turn_info.restart_interrupted, "Starting session with an open turn MUST be marked restart_interrupted");
    assert!(
        open_turn_info.turn.as_ref().is_some_and(|t| t.ended_at.is_some()),
        "open turn on Starting session must be finalized on restore"
    );
    assert!(
        hub.backlog("s-starting-open-turn", 0)
            .unwrap()
            .iter()
            .any(|e| matches!(&e.body, EventBody::Interrupted { reason } if reason == "restart")),
        "Starting session with an open turn must emit Interrupted(restart)"
    );
}

#[test]
fn rewind_rejects_watch_active_and_preserves_state_on_sqlite_truncate_error() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("rewind-safety.db");
    let hub = Hub::new(
        Store::open(&db).unwrap(),
        DaemonSettings { session_auto_rename: Some(false), ..Default::default() },
    );
    let _rx = live(&hub, "s-rw-safe", SessionMode::Structured, SessionStatus::Idle, 100);
    let rt = hub.get("s-rw-safe").unwrap();
    {
        let mut i = rt.info.lock().unwrap();
        i.tool = ToolKind::Claude;
        i.cwd = dir.path().display().to_string();
        i.checkpoints.push(TurnCheckpoint {
            turn: 1,
            user_seq: 1,
            turn_end_seq: Some(2),
            base_ref: "refs/yi/checkpoints/s-rw-safe/t1-1-base".into(),
            end_ref: None,
            files_changed: 0,
            added: 0,
            deleted: 0,
            paths: vec![],
        });
        hub.store.save_session(&i).unwrap();
    }
    let u1 = hub.emit_user_message("s-rw-safe", "Turn 1".into(), vec![], None, false);
    hub.emit("s-rw-safe", 0, EventBody::TurnEnd { stop_reason: Some("end_turn".into()), model: None });

    // 1) Reject rewind and rewind_undo while watch_active is true.
    rt.watch_active.store(true, Ordering::Relaxed);
    let err = hub.rewind("s-rw-safe", u1.seq, false).unwrap_err();
    assert_eq!(error_detail_of(&err).map(|d| d.key), Some("rewind.sessionBusy".into()));
    let undo_err = hub
        .rewind_undo("s-rw-safe", "refs/yi/checkpoints/s-rw-safe/undo-123")
        .unwrap_err();
    assert_eq!(error_detail_of(&undo_err).map(|d| d.key), Some("rewind.sessionBusy".into()));
    rt.watch_active.store(false, Ordering::Relaxed);

    // 2) Inject a SQLite failure during event delete and verify rt.info / rt.turn stay uncorrupted.
    let before_ext = rt.info.lock().unwrap().external_id.clone();
    let before_ckpts = rt.info.lock().unwrap().checkpoints.len();
    let before_token = rt.turn.lock().unwrap().resume_token;
    rt.turn.lock().unwrap().pending_handoff = Some("keep-me".into());
    {
        let raw_conn = rusqlite::Connection::open(&db).unwrap();
        raw_conn
            .execute_batch(
                "CREATE TRIGGER fail_events_delete BEFORE DELETE ON events BEGIN SELECT RAISE(ABORT, 'injected_truncate_failure'); END;",
            )
            .unwrap();
    }
    let trunc_err = hub.rewind("s-rw-safe", u1.seq, false);
    assert!(trunc_err.is_err(), "injected SQLite trigger must fail rewind");
    {
        let info = rt.info.lock().unwrap();
        assert_eq!(info.external_id, before_ext, "external_id must remain intact on SQLite error");
        assert_eq!(info.checkpoints.len(), before_ckpts, "checkpoints must remain intact on SQLite error");
    }
    {
        let turn_rt = rt.turn.lock().unwrap();
        assert_eq!(turn_rt.resume_token, before_token, "resume_token must remain intact on SQLite error");
        assert_eq!(turn_rt.pending_handoff.as_deref(), Some("keep-me"), "turn state must remain intact on SQLite error");
    }

    // 3) Inject a SQLite failure on `sessions` UPDATE after `DELETE FROM events` inside the same
    // atomic transaction and verify BOTH the event delete AND memory state are rolled back.
    {
        let raw_conn = rusqlite::Connection::open(&db).unwrap();
        raw_conn
            .execute_batch(
                "DROP TRIGGER fail_events_delete;
                 CREATE TRIGGER fail_sessions_update BEFORE UPDATE ON sessions BEGIN SELECT RAISE(ABORT, 'injected_session_save_failure'); END;",
            )
            .unwrap();
    }
    let save_err = hub.rewind("s-rw-safe", u1.seq, false);
    assert!(save_err.is_err(), "injected session UPDATE trigger must fail atomic rewind transaction");
    assert!(
        hub.backlog("s-rw-safe", 0).unwrap().iter().any(|e| e.seq == u1.seq),
        "events deletion must be rolled back atomically when saving SessionInfo fails"
    );
    assert_eq!(rt.info.lock().unwrap().external_id, before_ext);
    assert_eq!(rt.info.lock().unwrap().checkpoints.len(), before_ckpts);
    assert_eq!(rt.turn.lock().unwrap().pending_handoff.as_deref(), Some("keep-me"));
}

#[test]
fn launch_inner_after_delete_returns_not_found_and_delete_retires_proc() {
    let dir = tempfile::tempdir().unwrap();
    let accounts = Arc::new(crate::accounts::test_manager(
        dir.path().join("base"),
        dir.path().join("home"),
    ));
    let hub = Hub::with_accounts(Store::open_memory().unwrap(), DaemonSettings::default(), accounts);
    test_hold_launches(&hub);

    let mut rx = live(&hub, "s-del-race", SessionMode::Structured, SessionStatus::Idle, 10);
    let rt = hub.get("s-del-race").unwrap();
    {
        let mut i = rt.info.lock().unwrap();
        i.tool = ToolKind::Claude;
        i.cwd = dir.path().display().to_string();
        hub.store.save_session(&i).unwrap();
    }
    let spec = hub.spec_for(&hub.info("s-del-race").unwrap(), false, 120, 32).unwrap();
    let before_gen = rt.proc.lock().unwrap().generation;

    hub.delete("s-del-race").unwrap();
    assert!(matches!(rx.try_recv(), Ok(AdapterCmd::Kill)), "delete_with_opts must kill retired process");
    assert!(rt.proc.lock().unwrap().cmd.is_none(), "delete_with_opts must retire proc.cmd");
    let gen_after_delete = rt.proc.lock().unwrap().generation;
    assert!(gen_after_delete > before_gen);

    // Re-register a console_mcp proxy as if a racing spec_for prepared one right before launch_inner.
    let _ = hub.console_mcp.ensure_session("s-del-race", dir.path(), false);
    assert!(hub.console_mcp.mcp_config("s-del-race").is_some());

    let err = hub.launch_inner(&rt, spec, false).unwrap_err();
    let app = err.downcast_ref::<AppError>().expect("AppError");
    assert_eq!(app.code, error_codes::NOT_FOUND);
    assert_eq!(error_detail_of(&err).map(|d| d.key), Some("session.deleted".into()));
    assert!(rt.proc.lock().unwrap().cmd.is_none(), "deleted session must never install proc.cmd");
    assert_eq!(rt.proc.lock().unwrap().generation, gen_after_delete, "deleted session must not bump generation");
    assert!(hub.test_take_held_launches().is_empty(), "deleted session must never spawn an adapter");
    assert!(hub.console_mcp.mcp_config("s-del-race").is_none(), "prepared proxies must be cleaned up");
}

#[test]
fn relaunch_waits_for_old_process_exit_before_respawning_same_external_id() {
    let dir = tempfile::tempdir().unwrap();
    let accounts = Arc::new(crate::accounts::test_manager(
        dir.path().join("base"),
        dir.path().join("home"),
    ));
    let hub = Hub::with_accounts(Store::open_memory().unwrap(), DaemonSettings::default(), accounts);
    test_hold_launches(&hub);

    let mut rx = live(&hub, "s-relaunch-wait", SessionMode::Structured, SessionStatus::Idle, 10);
    let rt = hub.get("s-relaunch-wait").unwrap();
    {
        let mut i = rt.info.lock().unwrap();
        i.tool = ToolKind::Claude;
        i.cwd = dir.path().display().to_string();
        i.external_id = Some("ext-shared-lock".into());
        hub.store.save_session(&i).unwrap();
    }

    let released = Arc::new(AtomicBool::new(false));
    let released_bg = released.clone();
    let handle = std::thread::spawn(move || {
        if let Some(AdapterCmd::Kill) = rx.blocking_recv() {
            std::thread::sleep(std::time::Duration::from_millis(150));
            released_bg.store(true, Ordering::Release);
            drop(rx);
        }
    });

    let started = std::time::Instant::now();
    hub.relaunch(&rt).unwrap();
    let elapsed = started.elapsed();

    assert!(
        released.load(Ordering::Acquire),
        "relaunch must wait for the old process to drop rx before respawning on the same external_id"
    );
    assert!(elapsed >= std::time::Duration::from_millis(120));
    assert_eq!(hub.test_take_held_launches().len(), 1);
    handle.join().unwrap();
}

#[tokio::test]
async fn turn_boundary_and_auto_resume_toctou_guards() {
    let dir = tempfile::tempdir().unwrap();
    let accounts = Arc::new(crate::accounts::test_manager(
        dir.path().join("base"),
        dir.path().join("home"),
    ));
    let hub = Hub::with_accounts(
        Store::open_memory().unwrap(),
        DaemonSettings { session_auto_rename: Some(false), ..Default::default() },
        accounts,
    );
    test_hold_launches(&hub);

    // 1) plan_resume(..., late: true) rejects stale resume_token (clear / manual send) and changed account_id.
    let mut rx_probe = live(&hub, "s-fs18-probe", SessionMode::Structured, SessionStatus::Idle, 10);
    let rt_probe = hub.get("s-fs18-probe").unwrap();
    {
        let mut i = rt_probe.info.lock().unwrap();
        i.tool = ToolKind::Claude;
        i.cwd = dir.path().display().to_string();
        i.account_id = Some("acc-1".into());
        hub.store.save_session(&i).unwrap();
    }
    let tok_before_clear = rt_probe.turn.lock().unwrap().resume_token;
    // Close rx_probe promptly when clear sends Kill.
    let drop_task = tokio::spawn(async move {
        let _ = rx_probe.recv().await;
    });
    hub.clear("s-fs18-probe").await.unwrap();
    drop_task.await.unwrap();
    hub.plan_resume(
        "s-fs18-probe",
        now_ms() + 3_600_000,
        Some("five_hour".into()),
        true,
        Some((tok_before_clear, Some("acc-1".into()))),
    );
    assert!(hub.info("s-fs18-probe").unwrap().auto_resume.is_none(), "stale token after /clear must not arm auto_resume");

    let tok_after_clear = rt_probe.turn.lock().unwrap().resume_token;
    rt_probe.info.lock().unwrap().account_id = Some("acc-2".into());
    hub.plan_resume(
        "s-fs18-probe",
        now_ms() + 3_600_000,
        Some("five_hour".into()),
        true,
        Some((tok_after_clear, Some("acc-1".into()))),
    );
    assert!(hub.info("s-fs18-probe").unwrap().auto_resume.is_none(), "changed account_id must not arm auto_resume");

    // Manual send while limit_probing is true invalidates the in-flight probe token.
    let _rx_probe2 = crate::hub::test_attach_mock_adapter(&hub, "s-fs18-probe", SessionStatus::Idle);
    rt_probe.turn.lock().unwrap().limit_probing = true;
    let tok_before_send = rt_probe.turn.lock().unwrap().resume_token;
    hub.send("s-fs18-probe", "manual carry on", vec![], false, None).unwrap();
    assert_ne!(rt_probe.turn.lock().unwrap().resume_token, tok_before_send);
    assert!(!rt_probe.turn.lock().unwrap().limit_probing);
    rt_probe.info.lock().unwrap().status = SessionStatus::Idle;
    hub.plan_resume(
        "s-fs18-probe",
        now_ms() + 3_600_000,
        Some("five_hour".into()),
        true,
        Some((tok_before_send, Some("acc-2".into()))),
    );
    assert!(hub.info("s-fs18-probe").unwrap().auto_resume.is_none(), "manual send during probe must invalidate stale token");

    // Even after a probe has ALREADY cleared `limit_probing = false` (with `auto_resume == None`),
    // a concurrent `cancel_resume` / manual send MUST still unconditionally bump `resume_token`.
    let tok_post_probe_clear = rt_probe.turn.lock().unwrap().resume_token;
    assert!(!rt_probe.turn.lock().unwrap().limit_probing);
    assert!(hub.info("s-fs18-probe").unwrap().auto_resume.is_none());
    assert!(!hub.cancel_resume("s-fs18-probe", "manual"));
    assert_ne!(rt_probe.turn.lock().unwrap().resume_token, tok_post_probe_clear);
    hub.plan_resume(
        "s-fs18-probe",
        now_ms() + 3_600_000,
        Some("five_hour".into()),
        true,
        Some((tok_post_probe_clear, Some("acc-2".into()))),
    );
    assert!(
        hub.info("s-fs18-probe").unwrap().auto_resume.is_none(),
        "unconditional token bump in cancel_resume must block late probe after limit_probing was cleared"
    );

    // Matching (resume_token, account_id) on Idle DOES arm auto_resume.
    let tok_current = rt_probe.turn.lock().unwrap().resume_token;
    hub.plan_resume(
        "s-fs18-probe",
        now_ms() + 3_600_000,
        Some("five_hour".into()),
        true,
        Some((tok_current, Some("acc-2".into()))),
    );
    assert!(hub.info("s-fs18-probe").unwrap().auto_resume.is_some());
    hub.cancel_resume("s-fs18-probe", "test");

    // 2) queue_action("resume") holds dispatch while restart_pending, pending_enter_worktree, background_tasks, or watch_active is set.
    let mut rx_q = live(&hub, "s-fs18-q", SessionMode::Structured, SessionStatus::Idle, 10);
    let rt_q = hub.get("s-fs18-q").unwrap();
    {
        let mut i = rt_q.info.lock().unwrap();
        i.tool = ToolKind::Claude;
        i.cwd = dir.path().display().to_string();
        i.queue_paused = Some("user".into());
    }
    rt_q.queue.lock().unwrap().push_back(Queued {
        id: "q1".into(),
        text: "later".into(),
        images: vec![],
        now: false,
        origin: None,
        reads: vec![],
        human_takeover: false,
        schedule_id: None,
    });
    hub.sync_queue(&rt_q);

    rt_q.proc.lock().unwrap().restart_pending = true;
    hub.queue_action("s-fs18-q", &json!({ "action": "resume" })).unwrap();
    assert!(rx_q.try_recv().is_err(), "resume must not dispatch while restart_pending");
    assert_eq!(queue_texts(&hub, "s-fs18-q"), ["later"]);
    rt_q.proc.lock().unwrap().restart_pending = false;

    rt_q.turn.lock().unwrap().pending_enter_worktree = Some(PendingEnterWorktree {
        name: Some("wt".into()),
        branch: None,
        base: None,
    });
    hub.queue_action("s-fs18-q", &json!({ "action": "resume" })).unwrap();
    assert!(rx_q.try_recv().is_err(), "resume must not dispatch while pending_enter_worktree");
    rt_q.turn.lock().unwrap().pending_enter_worktree = None;

    rt_q.info.lock().unwrap().background_tasks.push(BackgroundTask {
        id: "bg-q".into(),
        kind: "local_bash".into(),
        description: "job".into(),
        started_at: 1,
        output_file: None,
        unstoppable: false,
        ..Default::default()
    });
    hub.queue_action("s-fs18-q", &json!({ "action": "resume" })).unwrap();
    assert!(rx_q.try_recv().is_err(), "resume must not dispatch while background_tasks non-empty");
    rt_q.info.lock().unwrap().background_tasks.clear();

    rt_q.watch_active.store(true, Ordering::Relaxed);
    hub.queue_action("s-fs18-q", &json!({ "action": "resume" })).unwrap();
    assert!(rx_q.try_recv().is_err(), "resume must not dispatch while watch_active");
    rt_q.watch_active.store(false, Ordering::Relaxed);

    hub.queue_action("s-fs18-q", &json!({ "action": "resume" })).unwrap();
    assert!(matches!(rx_q.try_recv(), Ok(AdapterCmd::Send(p)) if p.text == "later"));

    // 3) fire_resume cancels with "busy" and never injects CONTINUE_* into a Running turn.
    let mut rx_fire = live(&hub, "s-fs18-fire", SessionMode::Structured, SessionStatus::Running, 10);
    let rt_fire = hub.get("s-fs18-fire").unwrap();
    hub.test_set_auto_resume("s-fs18-fire", now_ms() + 60_000);
    let fire_tok = rt_fire.turn.lock().unwrap().resume_token;
    hub.fire_resume("s-fs18-fire", Some(fire_tok), "auto").unwrap();
    assert!(rx_fire.try_recv().is_err(), "fire_resume must not inject CONTINUE_* into a Running session");
    assert_eq!(limit_phases(&hub, "s-fs18-fire").last().map(String::as_str), Some("cancelled:busy"));

    // 4) after_turn skips deferred failover / worktree / restart when session is no longer Idle.
    let mut rx_after = live(&hub, "s-fs18-after", SessionMode::Structured, SessionStatus::Running, 10);
    let rt_after = hub.get("s-fs18-after").unwrap();
    {
        let mut turn_rt = rt_after.turn.lock().unwrap();
        turn_rt.pending_failover = Some(("backup-acc".into(), None, None));
        turn_rt.pending_enter_worktree = Some(PendingEnterWorktree {
            name: Some("wt-later".into()),
            branch: None,
            base: None,
        });
    }
    rt_after.proc.lock().unwrap().restart_pending = true;
    hub.after_turn("s-fs18-after", 0, None);
    assert!(rx_after.try_recv().is_err(), "after_turn must not kill or relaunch a Running session");
    assert!(rt_after.turn.lock().unwrap().pending_failover.is_none(), "stale failover cleared when no longer Idle");
    assert!(rt_after.turn.lock().unwrap().pending_enter_worktree.is_some(), "pending worktree preserved until Idle");
    assert!(rt_after.proc.lock().unwrap().restart_pending, "restart_pending preserved until Idle");
}

#[test]
fn retry_system_notices_clear_live_buffers_generically() {
    for key in [
        "session.retrying",
        "session.retryingGeneric",
        "claude.apiRetry",
        "claude.apiRetryStatus",
        "claude.apiRetryWait",
        "claude.apiRetryStatusWait",
        "claude.safeguardRetry",
        "custom.apiRetryWait",
    ] {
        let d = ErrorDetail::new(key);
        assert!(
            super::emit::is_retry_system_notice(Some(&d)),
            "expected `{key}` to be recognized as retry notice"
        );
    }
    assert!(!super::emit::is_retry_system_notice(None));
    assert!(!super::emit::is_retry_system_notice(Some(&ErrorDetail::new("worktree.entered"))));

    let (hub, em, _rx) = test_emitter();
    let rt = hub.get("s").unwrap();
    em.event(EventBody::AssistantDelta {
        id: "m1".into(),
        delta: "partial text".into(),
        delta_seq: None,
        after_seq: None,
    });
    em.event(EventBody::ThinkingDelta {
        id: "t1".into(),
        delta: "partial thought".into(),
        delta_seq: None,
        after_seq: None,
    });
    assert!(!rt.turn.lock().unwrap().live_text.is_empty());
    assert!(!rt.turn.lock().unwrap().live_thinking.is_empty());

    // Non-retry system notice must leave live buffers intact.
    em.event(EventBody::system_coded(
        ErrorDetail::new("worktree.entered").param("branch", "feat").param("base", "main"),
        "Entered worktree",
    ));
    assert!(!rt.turn.lock().unwrap().live_text.is_empty());
    assert!(!rt.turn.lock().unwrap().live_thinking.is_empty());

    // Provider retry notice clears stale pre-retry live text and thinking buffers.
    em.event(EventBody::system_coded(
        ErrorDetail::new("claude.apiRetryWait").param("secs", 5).param("attempt", 1),
        "API error, retrying in 5s",
    ));
    assert!(rt.turn.lock().unwrap().live_text.is_empty());
    assert!(rt.turn.lock().unwrap().live_thinking.is_empty());
}

#[test]
fn search_with_role_preserves_open_v2_and_custom_acp_agent_identity() {
    let hub = Hub::new(Store::open_memory().unwrap(), DaemonSettings::default());

    let _rx1 = live(&hub, "s-v2-open", SessionMode::Structured, SessionStatus::Idle, 10);
    {
        let rt = hub.get("s-v2-open").unwrap();
        let mut i = rt.info.lock().unwrap();
        i.tool = ToolKind::Acp;
        i.agent = Some(AgentId::builtin("kimi"));
        i.title = "Open V2 Session".into();
        hub.store.save_session(&i).unwrap();
    }
    hub.emit("s-v2-open", 0, user("needle_v2_identity open builtin"));

    let _rx2 = live(&hub, "s-custom-acp", SessionMode::Structured, SessionStatus::Idle, 20);
    {
        let rt = hub.get("s-custom-acp").unwrap();
        let mut i = rt.info.lock().unwrap();
        i.tool = ToolKind::Acp;
        i.agent = Some(AgentId::custom_acp("my-acp").unwrap());
        i.acp_agent_id = Some("my-acp".into());
        i.acp_agent_name = Some("My Custom ACP".into());
        i.title = "Custom ACP Session".into();
        hub.store.save_session(&i).unwrap();
    }
    hub.emit(
        "s-custom-acp",
        0,
        EventBody::AssistantText {
            id: "a1".into(),
            text: "needle_v2_identity custom acp reply".into(),
        },
    );

    let _rx3 = live(&hub, "s-v1-legacy", SessionMode::Structured, SessionStatus::Idle, 30);
    {
        let rt = hub.get("s-v1-legacy").unwrap();
        let mut i = rt.info.lock().unwrap();
        i.tool = ToolKind::Claude;
        i.agent = None;
        i.title = "Legacy Session".into();
        hub.store.save_session(&i).unwrap();
    }
    hub.emit("s-v1-legacy", 0, user("needle_v2_identity legacy session"));

    let hits = hub
        .search_with_role("needle_v2_identity", SearchMessageRole::All, 20)
        .unwrap();
    let arr = hits.as_array().expect("search result array");
    assert_eq!(arr.len(), 3);

    let h_open = arr.iter().find(|h| h["sessionId"] == "s-v2-open").expect("open v2 hit");
    assert_eq!(h_open["agent"], "kimi");
    assert_eq!(h_open["tool"], "acp");
    assert!(h_open.get("acpAgentId").is_none());

    let h_custom = arr.iter().find(|h| h["sessionId"] == "s-custom-acp").expect("custom acp hit");
    assert_eq!(h_custom["agent"], "acp:my-acp");
    assert_eq!(h_custom["tool"], "acp");
    assert_eq!(h_custom["acpAgentId"], "my-acp");
    assert_eq!(h_custom["acpAgentName"], "My Custom ACP");

    let h_legacy = arr.iter().find(|h| h["sessionId"] == "s-v1-legacy").expect("legacy hit");
    assert_eq!(h_legacy["agent"], "claude");
    assert_eq!(h_legacy["tool"], "claude");
    assert!(h_legacy.get("acpAgentId").is_none());
}

#[tokio::test]
async fn after_turn_deferred_relaunch_runs_off_adapter_task_without_stalling() {
    let dir = tempfile::tempdir().unwrap();
    let accounts = Arc::new(crate::accounts::test_manager(
        dir.path().join("base"),
        dir.path().join("home"),
    ));
    let hub = Hub::with_accounts(
        Store::open_memory().unwrap(),
        DaemonSettings { session_auto_rename: Some(false), ..Default::default() },
        accounts,
    );
    test_hold_launches(&hub);

    let mut rx = live(&hub, "s-after-relaunch", SessionMode::Structured, SessionStatus::Running, 10);
    let rt = hub.get("s-after-relaunch").unwrap();
    {
        let mut i = rt.info.lock().unwrap();
        i.tool = ToolKind::Claude;
        i.cwd = dir.path().display().to_string();
        i.external_id = Some("ext-shared-turn".into());
        hub.store.save_session(&i).unwrap();
    }
    rt.proc.lock().unwrap().restart_pending = true;
    let em = Emitter { hub: hub.clone(), sid: "s-after-relaunch".into(), gen: 0 };

    // On a Tokio runtime, TurnEnd -> after_turn offloads relaunch to spawn_blocking and returns
    // promptly so this adapter task can immediately handle AdapterCmd::Kill and drop `rx`.
    let started = std::time::Instant::now();
    em.event(EventBody::TurnEnd { stop_reason: Some("end_turn".into()), model: None });
    let turn_end_elapsed = started.elapsed();
    assert!(
        turn_end_elapsed < std::time::Duration::from_millis(400),
        "after_turn must not synchronously self-stall on relaunch exit wait (took {turn_end_elapsed:?})"
    );
    assert!(!rt.proc.lock().unwrap().restart_pending);

    // Adapter task receives Kill and drops `rx`, letting relaunch complete cleanly.
    let cmd = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
        .await
        .expect("timed out waiting for Kill")
        .expect("channel closed before Kill");
    assert!(matches!(cmd, AdapterCmd::Kill));
    drop(rx);

    let mut launched = false;
    for _ in 0..100 {
        if !hub.test_take_held_launches().is_empty() {
            launched = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(launched, "deferred relaunch must spawn replacement after old adapter drops rx");
}

#[test]
fn restore_gates_repaired_updated_at_and_uses_batch_max_seq_preserving_pending_clear() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("restore-gate.db");
    let switch = EventBody::AccountSwitched {
        from_id: Some("a1".into()),
        from_label: Some("A".into()),
        to_id: "a2".into(),
        to_label: "B".into(),
        reason: "host_active".into(),
        context_carried: "summary_injected".into(),
    };
    let mk_info = |id: &str, status: SessionStatus, last_seq: i64, updated_at: i64, pending_perms: u32| SessionInfo {
        id: id.into(),
        agent: None,
        tool: ToolKind::Claude,
        mode: SessionMode::Structured,
        cwd: "/tmp".into(),
        title: id.into(),
        title_auto: false,
        status,
        external_id: None,
        created_at: 500,
        updated_at,
        last_process_error_at: None,
        last_seq,
        pending_permissions: pending_perms,
        usage: Usage::default(),
        model: None,
        command: None,
        context_percent: None,
        permission_mode: None,
        effort: None,
        model_config_options: vec![],
        model_config_pending: false,
        pinned: false,
        parent_id: None,
        workspace_dir: None,
        side_chat: false,
        synced_users: None,
        auto_resume: None,
        auto_resume_paused: None,
        limit_hits: 0,
        computer_use: false,
        browser_use: false,
        browser_profile_id: None,
        pending: None,
        turn: None,
        bot: None,
        client_mcp: vec![],
        append_system_prompt: None,
        account_id: None,
        account_label: None,
        checkpoints: vec![],
        review: None,
        collab: None,
        worktree: None,
        queued: vec![],
        queue_paused: None,
        restart_interrupted: false,
        background_tasks: vec![],
        browser: None,
        acp_agent_id: None,
        acp_agent_name: None,
        ai_dispatched: false,
        user_taken_over: false,
        active_schedule_count: 0,
        schedule_count: Some(0),
    };

    // Seed initial pre-migration database with a polluted session, stale last_seq, and non-zero pending_permissions.
    {
        let store = Store::open(&db).unwrap();
        let s1 = mk_info("s-first", SessionStatus::Running, 1, 9000, 2);
        store.save_session(&s1).unwrap();
        store
            .append_event(
                "s-first",
                &Event {
                    seq: 1,
                    ts: 1500,
                    body: EventBody::TurnEnd { stop_reason: Some("end_turn".into()), model: None },
                },
            )
            .unwrap();
        store
            .append_event(
                "s-first",
                &Event {
                    seq: 2,
                    ts: 2500,
                    body: EventBody::Status { status: SessionStatus::Exited, message: None, detail: None },
                },
            )
            .unwrap();
        store
            .append_event("s-first", &Event { seq: 3, ts: 9000, body: switch.clone() })
            .unwrap();
        store.close_readers();
    }

    // First Hub::restore() executes the one-time repaired_updated_at pass, bumps last_seq via batch query,
    // clears pending_permissions to 0, and records the daemon_meta flag.
    {
        let hub1 = Hub::new(Store::open(&db).unwrap(), DaemonSettings::default());
        assert_eq!(
            hub1.store.meta_get("migration_repaired_updated_at_v1").unwrap().as_deref(),
            Some("1")
        );
        let s1 = hub1.info("s-first").unwrap();
        assert_eq!(s1.updated_at, 1500);
        // batch max_seqs_by_session advanced last_seq from 1 -> 3, and restart-interrupted recovery emitted seq 4.
        assert_eq!(s1.last_seq, 4);
        assert_eq!(s1.pending_permissions, 0);
        assert_eq!(s1.status, SessionStatus::Exited);
        let persisted1: HashMap<String, SessionInfo> = hub1
            .store
            .load_sessions()
            .unwrap()
            .into_iter()
            .map(|s| (s.id.clone(), s))
            .collect();
        assert_eq!(persisted1["s-first"].updated_at, 1500);
        assert_eq!(persisted1["s-first"].pending_permissions, 0);
        assert_eq!(persisted1["s-first"].last_seq, 3);
        assert_eq!(hub1.store.max_seq("s-first").unwrap(), 4);
        hub1.store.close_readers();
    }

    // Insert a second already-Exited session with stale pending_permissions, stale last_seq, and trailing AccountSwitched.
    {
        let store = Store::open(&db).unwrap();
        let s2 = mk_info("s-second", SessionStatus::Exited, 1, 9500, 3);
        store.save_session(&s2).unwrap();
        store
            .append_event(
                "s-second",
                &Event {
                    seq: 1,
                    ts: 1200,
                    body: EventBody::TurnEnd { stop_reason: Some("end_turn".into()), model: None },
                },
            )
            .unwrap();
        store
            .append_event("s-second", &Event { seq: 2, ts: 9500, body: switch })
            .unwrap();
        store.close_readers();
    }

    // Second Hub::restore() skips historical repaired_updated_at scan for updated_at > 0,
    // while still applying batch max_seqs_by_session and unconditionally clearing pending_permissions = 0.
    {
        let hub2 = Hub::new(Store::open(&db).unwrap(), DaemonSettings::default());
        let s1 = hub2.info("s-first").unwrap();
        assert_eq!(s1.updated_at, 1500);
        let s2 = hub2.info("s-second").unwrap();
        assert_eq!(s2.updated_at, 9500, "historical repaired_updated_at pass must be skipped once meta flag is set");
        assert_eq!(s2.last_seq, 2, "batch max_seqs_by_session must still advance last_seq");
        assert_eq!(s2.pending_permissions, 0, "Wave 4A pending_permissions clear must still run");
        let persisted2: HashMap<String, SessionInfo> = hub2
            .store
            .load_sessions()
            .unwrap()
            .into_iter()
            .map(|s| (s.id.clone(), s))
            .collect();
        assert_eq!(persisted2["s-second"].pending_permissions, 0);
        assert_eq!(persisted2["s-second"].last_seq, 2);
        hub2.store.close_readers();
    }
}

#[test]
fn restore_does_not_set_repaired_updated_at_flag_when_repair_query_fails() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("restore-repair-err.db");
    let s1 = SessionInfo {
        id: "s-repair-err".into(),
        agent: None,
        tool: ToolKind::Claude,
        mode: SessionMode::Structured,
        cwd: "/tmp".into(),
        title: "s-repair-err".into(),
        title_auto: false,
        status: SessionStatus::Exited,
        external_id: None,
        created_at: 500,
        updated_at: 9000,
        last_process_error_at: None,
        last_seq: 1,
        pending_permissions: 0,
        usage: Usage::default(),
        model: None,
        command: None,
        context_percent: None,
        permission_mode: None,
        effort: None,
        model_config_options: vec![],
        model_config_pending: false,
        pinned: false,
        parent_id: None,
        workspace_dir: None,
        side_chat: false,
        synced_users: None,
        auto_resume: None,
        auto_resume_paused: None,
        limit_hits: 0,
        computer_use: false,
        browser_use: false,
        browser_profile_id: None,
        pending: None,
        turn: None,
        bot: None,
        client_mcp: vec![],
        append_system_prompt: None,
        account_id: None,
        account_label: None,
        checkpoints: vec![],
        review: None,
        collab: None,
        worktree: None,
        queued: vec![],
        queue_paused: None,
        restart_interrupted: false,
        background_tasks: vec![],
        browser: None,
        acp_agent_id: None,
        acp_agent_name: None,
        ai_dispatched: false,
        user_taken_over: false,
        active_schedule_count: 0,
        schedule_count: Some(0),
    };

    let store = Store::open(&db).unwrap();
    store.save_session(&s1).unwrap();

    // Drop the `events` table out-of-band so `Store::repaired_updated_at` fails during `Hub::restore()`.
    {
        let raw = rusqlite::Connection::open(&db).unwrap();
        raw.execute_batch("PRAGMA busy_timeout=5000; DROP TABLE events;").unwrap();
    }

    let hub = Hub::new(store, DaemonSettings::default());
    assert_eq!(
        hub.store.meta_get("migration_repaired_updated_at_v1").unwrap(),
        None,
        "migration_repaired_updated_at_v1 must not be persisted when repaired_updated_at() fails"
    );
    hub.store.close_readers();
}

#[tokio::test]
async fn console_slash_subagent_expands_validates_before_queue_and_isolates_command_cache() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_string_lossy().into_owned();
    let mut settings = DaemonSettings::default();
    test_stub_agent_binaries(&mut settings);
    let hub = Hub::new(Store::open_memory().unwrap(), settings.clone());
    test_hold_launches(&hub);

    // 1) MAIN structured session: `/subagent <task>` persists clean user text, expands to `<yi-cmd name="subagent">`
    //    for the adapter (byte 0 is `<`, not `/`), and skips native slash deferral.
    let main_info = hub
        .create(CreateParams {
            agent: Some("claude".into()),
            tool: "claude".into(),
            cwd: cwd.clone(),
            permission_mode: Some("default".into()),
            ..Default::default()
        })
        .unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    {
        let rt = hub.get(&main_info.id).unwrap();
        let resolved = main_info
            .agent_id()
            .and_then(|aid| hub.accounts.resolve(&aid, main_info.account_id.as_deref()));
        let fp = hub.session_launch_fingerprint(&settings, &main_info, false, resolved.as_ref());
        let mut proc = rt.proc.lock().unwrap();
        proc.cmd = Some(tx);
        proc.mcp_fingerprint = fp;
        drop(proc);
        rt.info.lock().unwrap().status = SessionStatus::Idle;
    }
    hub.send(&main_info.id, "/subagent 帮我并行调研前后端", vec![], false, None)
        .unwrap();
    let sent_prompt = match rx.try_recv().unwrap() {
        AdapterCmd::Send(p) => p.text,
        other => panic!("expected AdapterCmd::Send, got {other:?}"),
    };
    assert!(
        !sent_prompt.trim_start().starts_with('/'),
        "expanded prompt must not start with `/`: {sent_prompt}"
    );
    assert!(sent_prompt.contains("<yi-cmd name=\"subagent\">"), "{sent_prompt}");
    assert!(sent_prompt.contains("spawn_subagent"), "{sent_prompt}");
    assert!(sent_prompt.contains("wait_subagent"), "{sent_prompt}");
    assert!(sent_prompt.ends_with("帮我并行调研前后端"), "{sent_prompt}");

    let (events, _) = hub.store.events_tail(&main_info.id, None, 20).unwrap();
    let user_msg = events.iter().find_map(|e| match &e.body {
        EventBody::UserMessage { text, .. } => Some(text.as_str()),
        _ => None,
    });
    assert_eq!(user_msg, Some("/subagent 帮我并行调研前后端"));

    // 2) `strip_handoff_prefix` strips attributed `<yi-cmd name="subagent">` blocks cleanly
    assert_eq!(
        super::deliver::strip_handoff_prefix("<yi-cmd name=\"subagent\">\nrules\n</yi-cmd>\n\n重构登录模块"),
        "重构登录模块"
    );

    // 3) Paths like `/subagent/foo` or unrelated `/subagents` are NOT intercepted as `/subagent`
    assert!(crate::console_mcp::commands::match_command("/subagent/foo").is_none());
    assert!(crate::console_mcp::commands::match_command("/subagents list").is_none());
    assert_eq!(
        crate::console_mcp::commands::match_command("/SUBAGENT   check auth").map(|(c, b)| (c.name, b)),
        Some(("subagent", "check auth"))
    );

    // 4) Empty & context-only `/subagent` expand cleanly with fallback prose
    let empty_expanded = crate::console_mcp::commands::expand_command(
        &main_info,
        &crate::console_mcp::commands::COMMANDS[0],
        "",
    );
    assert!(empty_expanded.contains("Based on our conversation so far"), "{empty_expanded}");
    let ctx_only = "<yi-context kind=\"code\" path=\"src/lib.rs\" lines=\"1-5\" comment=\"a > b\">\nfn main() {}\n</yi-context>";
    let ctx_expanded = crate::console_mcp::commands::expand_command(
        &main_info,
        &crate::console_mcp::commands::COMMANDS[0],
        ctx_only,
    );
    assert!(ctx_expanded.contains("Based on the attached context"), "{ctx_expanded}");
    assert!(ctx_expanded.contains(ctx_only), "{ctx_expanded}");

    // 4b) P1 #3: queued `/subagent` (even when body itself starts with `/`) can be steered mid-turn
    {
        let rt = hub.get(&main_info.id).unwrap();
        rt.info.lock().unwrap().status = SessionStatus::Running;
    }
    hub.send_with_delivery(
        &main_info.id,
        "/subagent /my-skill check auth",
        vec![],
        true,
        SendDelivery::Queue,
        None,
        vec![],
        false,
    )
    .unwrap();
    let queued_sub_id = hub.get(&main_info.id).unwrap().queue.lock().unwrap()[0].id.clone();
    let steered = hub
        .queue_action(&main_info.id, &json!({"action": "steer", "id": queued_sub_id}))
        .unwrap();
    assert_eq!(steered["steered"], true);
    let steered_prompt = match rx.try_recv().unwrap() {
        AdapterCmd::Send(p) => p.text,
        other => panic!("expected steered AdapterCmd::Send, got {other:?}"),
    };
    assert!(steered_prompt.starts_with("<yi-cmd name=\"subagent\">"), "{steered_prompt}");
    assert!(steered_prompt.ends_with("/my-skill check auth"), "{steered_prompt}");

    // 5) P0 #2: Busy `plan`-mode session rejects `/subagent` BEFORE enqueueing (queue stays empty!)
    let plan_info = hub
        .create(CreateParams {
            agent: Some("claude".into()),
            tool: "claude".into(),
            cwd: cwd.clone(),
            permission_mode: Some("plan".into()),
            ..Default::default()
        })
        .unwrap();
    let (ptx, _prx) = tokio::sync::mpsc::unbounded_channel();
    {
        let rt = hub.get(&plan_info.id).unwrap();
        rt.proc.lock().unwrap().cmd = Some(ptx);
        rt.info.lock().unwrap().status = SessionStatus::Running;
    }
    let err = hub
        .send(&plan_info.id, "/subagent run something", vec![], true, None)
        .unwrap_err();
    let app_err = err.downcast_ref::<AppError>().expect("AppError expected");
    assert_eq!(
        app_err.detail.as_ref().map(|d| d.key.as_str()),
        Some("console.slashUnavailable")
    );
    assert!(
        hub.get(&plan_info.id).unwrap().queue.lock().unwrap().is_empty(),
        "unauthorized /subagent must be rejected before entering rt.queue"
    );

    // 5b) P1 #4: editing an already-queued message into `/subagent` is also rejected on unauthorized sessions
    hub.send_with_delivery(
        &plan_info.id,
        "regular follow-up",
        vec![],
        true,
        SendDelivery::Queue,
        None,
        vec![],
        false,
    )
    .unwrap();
    let plan_qid = hub.get(&plan_info.id).unwrap().queue.lock().unwrap()[0].id.clone();
    let edit_err = hub
        .queue_action(
            &plan_info.id,
            &json!({"action": "edit", "id": plan_qid, "text": "/subagent sneak past"}),
        )
        .unwrap_err();
    let edit_app_err = edit_err.downcast_ref::<AppError>().expect("AppError expected");
    assert_eq!(
        edit_app_err.detail.as_ref().map(|d| d.key.as_str()),
        Some("console.slashUnavailable")
    );
    assert_eq!(
        hub.get(&plan_info.id).unwrap().queue.lock().unwrap()[0].text,
        "regular follow-up"
    );

    // 6) P0 #2b: Terminal mode passes `/subagent` through untouched (no structured slash interception)
    let term_info = hub
        .create(CreateParams {
            agent: Some("claude".into()),
            tool: "claude".into(),
            mode: Some(SessionMode::Terminal),
            cwd: cwd.clone(),
            ..Default::default()
        })
        .unwrap();
    let (ttx, mut trx) = tokio::sync::mpsc::unbounded_channel();
    {
        let rt = hub.get(&term_info.id).unwrap();
        rt.proc.lock().unwrap().cmd = Some(ttx);
        rt.info.lock().unwrap().status = SessionStatus::Idle;
    }
    hub.send(&term_info.id, "/subagent raw", vec![], false, None).unwrap();
    match trx.try_recv().unwrap() {
        AdapterCmd::Send(p) => assert_eq!(p.text, "/subagent raw"),
        other => panic!("expected terminal raw pass-through, got {other:?}"),
    }

    // 7) P1 #1a & #1d: `session_commands_async` merges console commands at exit ONLY (zero cache pollution across same cwd)
    let main_cmds = hub.session_commands_async(&main_info.id).await.unwrap();
    assert!(
        main_cmds.iter().any(|c| c.name == "subagent" && c.kind.as_deref() == Some("console")),
        "MAIN default session should list /subagent: {main_cmds:?}"
    );
    assert!(
        !hub.session_commands(&main_info.id).unwrap().iter().any(|c| c.name == "subagent"),
        "raw tool command cache must never be polluted by console slash commands"
    );
    let plan_cmds = hub.session_commands_async(&plan_info.id).await.unwrap();
    assert!(
        !plan_cmds.iter().any(|c| c.name == "subagent"),
        "plan-mode session in same cwd must NOT receive /subagent from shared cache: {plan_cmds:?}"
    );
    let merged = crate::console_mcp::commands::merge_console_commands(
        vec![
            SlashCommand {
                name: "SUBAGENT".into(),
                description: "tool dup".into(),
                hint: String::new(),
                kind: None,
                display_name: None,
                scope: None,
            },
            SlashCommand {
                name: "review".into(),
                description: "native review".into(),
                hint: String::new(),
                kind: None,
                display_name: None,
                scope: None,
            },
        ],
        vec![SlashCommand {
            name: "subagent".into(),
            description: "console subagent".into(),
            hint: "<task>".into(),
            kind: Some("console".into()),
            display_name: None,
            scope: Some("yi-console".into()),
        }],
    );
    assert_eq!(merged.len(), 2);
    assert_eq!(merged[0].name, "subagent");
    assert_eq!(merged[0].kind.as_deref(), Some("console"));
    assert_eq!(merged[1].name, "review");

    // Unauthorized console commands (empty `console_cmds`) still strip colliding base entries
    // while leaving unrelated names (`subagents`, `subagent/foo`) untouched.
    let trimmed = crate::console_mcp::commands::merge_console_commands(
        vec![
            SlashCommand {
                name: "SubAgent".into(),
                description: "local colliding skill".into(),
                hint: String::new(),
                kind: Some("skill".into()),
                display_name: None,
                scope: Some("repo".into()),
            },
            SlashCommand {
                name: "subagents".into(),
                description: "plural skill".into(),
                hint: String::new(),
                kind: Some("skill".into()),
                display_name: None,
                scope: Some("repo".into()),
            },
            SlashCommand {
                name: "subagent/foo".into(),
                description: "nested".into(),
                hint: String::new(),
                kind: Some("skill".into()),
                display_name: None,
                scope: Some("repo".into()),
            },
        ],
        vec![],
    );
    assert_eq!(
        trimmed.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
        vec!["subagents", "subagent/foo"]
    );
}

#[tokio::test]
async fn agent_commands_strict_readonly_account_isolation_terminal_guard_and_missing_cwd() {
    let tmp = tempfile::tempdir().unwrap();
    let (base, home, repo_a, repo_b) = (
        tmp.path().join("yi-base"),
        tmp.path().join("home"),
        tmp.path().join("repo-a"),
        tmp.path().join("repo-b"),
    );
    std::fs::create_dir_all(&base).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&repo_a).unwrap();
    std::fs::create_dir_all(&repo_b).unwrap();
    let accounts = Arc::new(crate::accounts::test_manager(base.clone(), home.clone()));
    let hub = Hub::with_accounts(
        Store::open_memory().unwrap(),
        DaemonSettings::default(),
        accounts.clone(),
    );

    let acc_a = accounts
        .save(crate::accounts::SaveAccountRequest {
            agent: AgentId::builtin("claude"),
            id: None,
            label: Some("AccA".into()),
            auth_kind: Some(AccountAuthKind::ApiKey),
            allow_auto_failover: None,
            priority: None,
            api_config: Some(ApiKeyConfig {
                api_key: "sk-acc-a".into(),
                ..Default::default()
            }),
            verified_identity: None,
            activate: true,
        })
        .unwrap()
        .id;
    let acc_b = accounts
        .save(crate::accounts::SaveAccountRequest {
            agent: AgentId::builtin("claude"),
            id: None,
            label: Some("AccB".into()),
            auth_kind: Some(AccountAuthKind::ApiKey),
            allow_auto_failover: None,
            priority: None,
            api_config: Some(ApiKeyConfig {
                api_key: "sk-acc-b".into(),
                ..Default::default()
            }),
            verified_identity: None,
            activate: false,
        })
        .unwrap()
        .id;

    // Distinct account-scoped skills + repo skill + colliding `subagent` skill
    let skill_a_dir = accounts.profile_home(&AgentId::builtin("claude"), &acc_a).join("skills/only-a");
    let skill_b_dir = accounts.profile_home(&AgentId::builtin("claude"), &acc_b).join("skills/only-b");
    std::fs::create_dir_all(&skill_a_dir).unwrap();
    std::fs::create_dir_all(&skill_b_dir).unwrap();
    std::fs::write(skill_a_dir.join("SKILL.md"), "---\nname: only-a\ndescription: A\n---\n").unwrap();
    std::fs::write(skill_b_dir.join("SKILL.md"), "---\nname: only-b\ndescription: B\n---\n").unwrap();
    std::fs::create_dir_all(repo_a.join(".claude/skills/subagent")).unwrap();
    std::fs::write(
        repo_a.join(".claude/skills/subagent/SKILL.md"),
        "---\nname: subagent\ndescription: Colliding local skill\n---\n",
    )
    .unwrap();
    std::fs::create_dir_all(repo_b.join(".claude/skills/repo-b-only")).unwrap();
    std::fs::write(
        repo_b.join(".claude/skills/repo-b-only/SKILL.md"),
        "---\nname: repo-b-only\ndescription: Repo B\n---\n",
    )
    .unwrap();

    // 1. Account A & B and Repo A & B are strictly isolated; colliding local `subagent` skill is
    //    suppressed in `plan` mode and replaced by console `/subagent` in `default` mode.
    let cmds_a_plan = hub
        .agent_commands_async(AgentCommandsQuery {
            agent_id: AgentId::builtin("claude"),
            cwd: repo_a.clone(),
            account_id: Some(acc_a.clone()),
            mode: SessionMode::Structured,
            permission_mode: Some("plan".into()),
        })
        .await
        .unwrap();
    assert!(cmds_a_plan.iter().any(|c| c.name == "only-a"));
    assert!(!cmds_a_plan.iter().any(|c| c.name == "only-b"));
    assert!(!cmds_a_plan.iter().any(|c| c.name.eq_ignore_ascii_case("subagent")));

    let cmds_b_default = hub
        .agent_commands_async(AgentCommandsQuery {
            agent_id: AgentId::builtin("claude"),
            cwd: repo_b.clone(),
            account_id: Some(acc_b.clone()),
            mode: SessionMode::Structured,
            permission_mode: Some("default".into()),
        })
        .await
        .unwrap();
    assert!(cmds_b_default.iter().any(|c| c.name == "only-b"));
    assert!(cmds_b_default.iter().any(|c| c.name == "repo-b-only"));
    assert!(!cmds_b_default.iter().any(|c| c.name == "only-a"));
    assert!(cmds_b_default
        .iter()
        .any(|c| c.name == "subagent" && c.kind.as_deref() == Some("console")));

    // 2. Explicit missing account fails with structured `NOT_FOUND` (`account.selectedNotFound`),
    //    never falling back to active account A or polluting caches.
    let missing_err = hub
        .agent_commands_async(AgentCommandsQuery {
            agent_id: AgentId::builtin("claude"),
            cwd: repo_a.clone(),
            account_id: Some("missing-account-id".into()),
            mode: SessionMode::Structured,
            permission_mode: Some("default".into()),
        })
        .await
        .unwrap_err();
    let app = missing_err.downcast_ref::<AppError>().expect("expected structured AppError");
    assert_eq!(app.code, error_codes::NOT_FOUND);
    assert_eq!(app.detail.as_ref().map(|d| d.key.as_str()), Some("account.selectedNotFound"));

    // 3. Memory cache hit on API Key account (Codex) must NEVER call `resolve_launch` / create profile files!
    let cx_acc = accounts
        .save(crate::accounts::SaveAccountRequest {
            agent: AgentId::builtin("codex"),
            id: None,
            label: Some("CodexKey".into()),
            auth_kind: Some(AccountAuthKind::ApiKey),
            allow_auto_failover: None,
            priority: None,
            api_config: Some(ApiKeyConfig {
                api_key: "sk-codex-readonly".into(),
                ..Default::default()
            }),
            verified_identity: None,
            activate: true,
        })
        .unwrap()
        .id;
    let cx_profile_dir = accounts.profile_home(&AgentId::builtin("codex"), &cx_acc);
    let _ = std::fs::remove_dir_all(&cx_profile_dir);
    assert!(!cx_profile_dir.exists(), "precondition: profile dir removed before readonly cache hit");

    let cx_key = super::command_cache_key("codex", &repo_a.to_string_lossy(), Some(&cx_acc));
    hub.tool_commands.lock().unwrap().insert(
        cx_key,
        vec![SlashCommand {
            name: "cached-cx".into(),
            description: "Cached".into(),
            hint: String::new(),
            kind: Some("skill".into()),
            display_name: None,
            scope: Some("repo".into()),
        }],
    );

    let cx_hit = hub
        .agent_commands_async(AgentCommandsQuery {
            agent_id: AgentId::builtin("codex"),
            cwd: repo_a.clone(),
            account_id: Some(cx_acc.clone()),
            mode: SessionMode::Structured,
            permission_mode: Some("default".into()),
        })
        .await
        .unwrap();
    assert!(cx_hit.iter().any(|c| c.name == "cached-cx"));
    assert!(
        !cx_profile_dir.exists(),
        "cache-hit agents.commands must stay strictly read-only and never write profile files"
    );

    // 4. Terminal mode MUST NOT leak Structured cached commands (both `agents.commands` and `session.commands`).
    let cx_term = hub
        .agent_commands_async(AgentCommandsQuery {
            agent_id: AgentId::builtin("codex"),
            cwd: repo_a.clone(),
            account_id: Some(cx_acc.clone()),
            mode: SessionMode::Terminal,
            permission_mode: Some("default".into()),
        })
        .await
        .unwrap();
    assert!(cx_term.is_empty(), "terminal agents.commands must not leak structured cache");

    let _rx = live(&hub, "cx-term-sess", SessionMode::Terminal, SessionStatus::Idle, 10);
    {
        let rt = hub.get("cx-term-sess").unwrap();
        let mut info = rt.info.lock().unwrap();
        info.tool = ToolKind::Codex;
        info.agent = Some(AgentId::builtin("codex"));
        info.cwd = repo_a.to_string_lossy().into_owned();
        info.account_id = Some(cx_acc.clone());
    }
    assert!(
        hub.session_commands_async("cx-term-sess").await.unwrap().is_empty(),
        "terminal session.commands must not leak structured cache"
    );

    // 5. Non-existent `cwd` degrades cleanly to persisted/default commands without spawning a probe.
    let missing_dir = tmp.path().join("does-not-exist");
    let cx_missing_dir = hub
        .agent_commands_async(AgentCommandsQuery {
            agent_id: AgentId::builtin("codex"),
            cwd: missing_dir,
            account_id: Some(cx_acc),
            mode: SessionMode::Structured,
            permission_mode: Some("plan".into()),
        })
        .await
        .unwrap();
    assert!(cx_missing_dir.iter().any(|c| c.name == "compact"));
    assert!(!cx_profile_dir.exists(), "missing-cwd fallback must stay read-only");
}

#[test]
fn create_prevalidation_rejects_unauthorized_console_slash_with_zero_side_effects() {
    let tmp = tempfile::tempdir().unwrap();
    let (base, home, repo) = (
        tmp.path().join("yi-base"),
        tmp.path().join("home"),
        tmp.path().join("repo"),
    );
    std::fs::create_dir_all(&base).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&repo).unwrap();
    // Initialize a real git repo so worktree creation would succeed if pre-validation didn't stop it
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .current_dir(&repo)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
    };
    git(&["init", "-b", "main"]);
    git(&["config", "user.email", "test@example.com"]);
    git(&["config", "user.name", "Test"]);
    std::fs::write(repo.join("README.md"), "hi\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-m", "init"]);

    let accounts = Arc::new(crate::accounts::test_manager(base.clone(), home.clone()));
    let mut settings = DaemonSettings::default();
    settings.worktree_root = Some(tmp.path().join("wt-root").to_string_lossy().into_owned());
    let hub = Hub::with_accounts(Store::open_memory().unwrap(), settings, accounts.clone());

    let cx_acc = accounts
        .save(crate::accounts::SaveAccountRequest {
            agent: AgentId::builtin("codex"),
            id: None,
            label: Some("CodexApi".into()),
            auth_kind: Some(AccountAuthKind::ApiKey),
            allow_auto_failover: None,
            priority: None,
            api_config: Some(ApiKeyConfig {
                api_key: "sk-zero-side-effects".into(),
                ..Default::default()
            }),
            verified_identity: None,
            activate: false,
        })
        .unwrap()
        .id;
    let cx_profile_dir = accounts.profile_home(&AgentId::builtin("codex"), &cx_acc);
    let _ = std::fs::remove_dir_all(&cx_profile_dir);
    assert!(!cx_profile_dir.exists());

    // 1. Direct `prompt` + `plan` + `worktree: true`: rejected with FORBIDDEN before profile write / worktree / DB save.
    let err1 = hub
        .create(CreateParams {
            agent: Some("codex".into()),
            tool: "codex".into(),
            cwd: repo.to_string_lossy().into_owned(),
            mode: Some(SessionMode::Structured),
            account_id: Some(cx_acc.clone()),
            permission_mode: Some("plan".into()),
            prompt: Some("/subagent audit code".into()),
            worktree: true,
            ..Default::default()
        })
        .unwrap_err();
    assert_eq!(err1.downcast_ref::<AppError>().map(|e| e.code), Some(error_codes::FORBIDDEN));
    assert!(!cx_profile_dir.exists(), "rejected create must NOT write account profile files");
    assert!(!tmp.path().join("wt-root").exists(), "rejected create must NOT create a worktree");
    assert!(hub.store.load_sessions().unwrap().is_empty(), "rejected create must NOT save a session");

    // 2. Deferred `pending_prompt` (file upload path) + `plan` + `worktree: true`: also rejected with ZERO side effects.
    let err2 = hub
        .create(CreateParams {
            agent: Some("codex".into()),
            tool: "codex".into(),
            cwd: repo.to_string_lossy().into_owned(),
            mode: Some(SessionMode::Structured),
            account_id: Some(cx_acc.clone()),
            permission_mode: Some("plan".into()),
            pending_prompt: Some("/subagent audit with attachment".into()),
            worktree: true,
            ..Default::default()
        })
        .unwrap_err();
    assert_eq!(err2.downcast_ref::<AppError>().map(|e| e.code), Some(error_codes::FORBIDDEN));
    assert!(!cx_profile_dir.exists());
    assert!(!tmp.path().join("wt-root").exists());
    assert!(hub.store.load_sessions().unwrap().is_empty());

    // 3. Conflicting `prompt` + `pending_prompt` and `pending_prompt` + `images` return INVALID_PARAMS.
    let err_both = hub
        .create(CreateParams {
            agent: Some("codex".into()),
            tool: "codex".into(),
            cwd: repo.to_string_lossy().into_owned(),
            prompt: Some("a".into()),
            pending_prompt: Some("b".into()),
            ..Default::default()
        })
        .unwrap_err();
    let app_both = err_both.downcast_ref::<AppError>().unwrap();
    assert_eq!(app_both.code, error_codes::INVALID_PARAMS);
    assert_eq!(app_both.detail.as_ref().map(|d| d.key.as_str()), Some("session.conflictingPrompts"));

    let err_imgs = hub
        .create(CreateParams {
            agent: Some("codex".into()),
            tool: "codex".into(),
            cwd: repo.to_string_lossy().into_owned(),
            pending_prompt: Some("b".into()),
            images: vec![IncomingImage {
                mime_type: "image/png".into(),
                data: "AA==".into(),
            }],
            ..Default::default()
        })
        .unwrap_err();
    let app_imgs = err_imgs.downcast_ref::<AppError>().unwrap();
    assert_eq!(app_imgs.code, error_codes::INVALID_PARAMS);
    assert_eq!(
        app_imgs.detail.as_ref().map(|d| d.key.as_str()),
        Some("session.pendingPromptWithImages")
    );

    // 4. Bot/review/collab/side-chat caller roles are checked against real CallerContext before side effects.
    let err_bot = hub
        .create(CreateParams {
            agent: Some("codex".into()),
            tool: "codex".into(),
            cwd: repo.to_string_lossy().into_owned(),
            mode: Some(SessionMode::Structured),
            permission_mode: Some("bypass".into()),
            prompt: Some("/subagent bot must not spawn".into()),
            bot: Some(yi_proto::BotLink {
                bot_id: "b1".into(),
                bot_name: "Bot".into(),
                role: "bot".into(),
                task_id: None,
                client_id: String::new(),
            }),
            ..Default::default()
        })
        .unwrap_err();
    assert_eq!(err_bot.downcast_ref::<AppError>().map(|e| e.code), Some(error_codes::FORBIDDEN));
    assert!(hub.store.load_sessions().unwrap().is_empty());
}

#[tokio::test]
async fn command_flights_bounds_concurrency_coalesces_when_full_preserves_app_error_and_prevents_aba() {
    use std::sync::atomic::AtomicUsize;

    let sample = SlashCommand {
        name: "lint".into(),
        description: "Lint".into(),
        hint: String::new(),
        kind: Some("skill".into()),
        display_name: None,
        scope: Some("repo".into()),
    };

    // 1. Structured AppError + anyhow::Context survives watch::channel intact for all waiters.
    let flights_err = Arc::new(super::CommandFlights::default());
    let res_err = flights_err
        .run("codex|/repo|deleted-acc".into(), || async {
            let base: anyhow::Error = AppError::coded(
                error_codes::NOT_FOUND,
                "account.selectedNotFound",
                "Selected account not found: deleted-acc",
            )
            .param("id", "deleted-acc")
            .into();
            Err(base.context("while probing skills"))
        })
        .await
        .unwrap_err();
    let app = res_err.downcast_ref::<AppError>().expect("AppError must survive CommandFlights");
    assert_eq!(app.code, error_codes::NOT_FOUND);
    assert_eq!(app.detail.as_ref().map(|d| d.key.as_str()), Some("account.selectedNotFound"));
    assert!(app.message.contains("while probing skills"));

    // 2. Capacity check allows existing key coalescing even when full, rejects new distinct key,
    //    and enforces permit wait timeout cleanly.
    let flights_cap = Arc::new(super::CommandFlights::with_limits(
        1,
        2,
        std::time::Duration::from_millis(80),
    ));
    let entered1 = Arc::new(tokio::sync::Notify::new());
    let release1 = Arc::new(tokio::sync::Notify::new());
    let e1 = Arc::clone(&entered1);
    let r1 = Arc::clone(&release1);
    let f_a = Arc::clone(&flights_cap);
    let s_a = sample.clone();
    let t_a = tokio::spawn(async move {
        f_a.run("k1".into(), move || async move {
            e1.notify_one();
            r1.notified().await;
            Ok(vec![s_a])
        })
        .await
    });
    entered1.notified().await;

    // 2nd distinct key enters wait queue (map.len() == 2 == max_inflight)
    let f_b = Arc::clone(&flights_cap);
    let t_b = tokio::spawn(async move {
        f_b.run("k2".into(), || async { Ok(vec![]) }).await
    });
    tokio::task::yield_now().await;

    // 3rd distinct key while full -> rejected immediately with BusyTimeout (`session.commandsProbeBusy`)
    let err_full = flights_cap
        .run("k3".into(), || async { Ok(vec![]) })
        .await
        .unwrap_err();
    assert_eq!(
        err_full
            .downcast_ref::<AppError>()
            .and_then(|a| a.detail.as_ref())
            .map(|d| d.key.as_str()),
        Some("session.commandsProbeBusy")
    );

    // Coalescing onto already-present `k1` MUST STILL SUCCEED even while `map.len() == max_inflight`!
    let f_a_dup = Arc::clone(&flights_cap);
    let t_a_dup = tokio::spawn(async move {
        f_a_dup
            .run("k1".into(), || async { panic!("must coalesce with existing k1") })
            .await
    });

    // Wait for `k2` to hit its 80ms semaphore wait timeout, then release `k1`.
    let res_b = t_b.await.unwrap().unwrap_err();
    assert_eq!(
        res_b
            .downcast_ref::<AppError>()
            .and_then(|a| a.detail.as_ref())
            .map(|d| d.key.as_str()),
        Some("session.commandsProbeBusy")
    );
    release1.notify_one();
    assert_eq!(t_a.await.unwrap().unwrap(), vec![sample.clone()]);
    assert_eq!(t_a_dup.await.unwrap().unwrap(), vec![sample.clone()]);
    assert!(flights_cap.map.lock().unwrap().is_empty());

    // 3. ABA + zero-waiter early-abandonment test:
    //    Hold the single permit with `blocker`, queue F1 for `aba-key`, drop F1's waiter future
    //    before `blocker` releases so F1 sees `receiver_count <= 1`, early-exits, disarms its guard,
    //    and immediately register F2 for `aba-key` and verify F2 stays coalesced and intact.
    let flights_aba = Arc::new(super::CommandFlights::with_limits(
        1,
        4,
        std::time::Duration::from_secs(5),
    ));
    let blk_in = Arc::new(tokio::sync::Notify::new());
    let blk_rel = Arc::new(tokio::sync::Notify::new());
    let bi = Arc::clone(&blk_in);
    let br = Arc::clone(&blk_rel);
    let f_blk = Arc::clone(&flights_aba);
    let t_blk = tokio::spawn(async move {
        f_blk
            .run("blocker".into(), move || async move {
                bi.notify_one();
                br.notified().await;
                Ok(vec![])
            })
            .await
    });
    blk_in.notified().await;

    let f1_started = Arc::new(AtomicUsize::new(0));
    let f1_cnt = Arc::clone(&f1_started);
    let f_ab1 = Arc::clone(&flights_aba);
    let f1_handle = tokio::spawn(async move {
        f_ab1
            .run("aba-key".into(), move || async move {
                f1_cnt.fetch_add(1, Ordering::SeqCst);
                Ok(vec![])
            })
            .await
    });
    // Wait until F1 is registered in map, then abort its caller future while it is still waiting on permit
    for _ in 0..50 {
        if flights_aba.map.lock().unwrap().contains_key("aba-key") {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(flights_aba.map.lock().unwrap().contains_key("aba-key"));
    f1_handle.abort();
    let _ = f1_handle.await;

    // Release blocker -> F1 acquires permit, sees receiver_count <= 1, skips work(), removes key & disarms!
    blk_rel.notify_one();
    t_blk.await.unwrap().unwrap();
    for _ in 0..100 {
        if flights_aba.map.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert_eq!(f1_started.load(Ordering::SeqCst), 0, "abandoned F1 must not invoke work()");
    assert!(flights_aba.map.lock().unwrap().is_empty());

    // Immediately register F2 on `aba-key` and verify a 3rd caller shares F2 cleanly
    let f2_in = Arc::new(tokio::sync::Notify::new());
    let f2_rel = Arc::new(tokio::sync::Notify::new());
    let f2i = Arc::clone(&f2_in);
    let f2r = Arc::clone(&f2_rel);
    let f2_calls = Arc::new(AtomicUsize::new(0));
    let f2c = Arc::clone(&f2_calls);
    let f_ab2 = Arc::clone(&flights_aba);
    let s2 = sample.clone();
    let t_f2 = tokio::spawn(async move {
        f_ab2
            .run("aba-key".into(), move || async move {
                f2c.fetch_add(1, Ordering::SeqCst);
                f2i.notify_one();
                f2r.notified().await;
                Ok(vec![s2])
            })
            .await
    });
    f2_in.notified().await;
    let f_ab3 = Arc::clone(&flights_aba);
    let t_f3 = tokio::spawn(async move {
        f_ab3
            .run("aba-key".into(), || async { panic!("caller 3 must coalesce into F2") })
            .await
    });
    tokio::task::yield_now().await;
    f2_rel.notify_one();
    assert_eq!(t_f2.await.unwrap().unwrap(), vec![sample.clone()]);
    assert_eq!(t_f3.await.unwrap().unwrap(), vec![sample]);
    assert_eq!(f2_calls.load(Ordering::SeqCst), 1);
    assert!(flights_aba.map.lock().unwrap().is_empty());
}

#[test]
fn normalize_command_cwd_separates_unix_and_windows_rules_and_keeps_invalidation_prefix() {
    // Unix preserves backslashes, case, and significant whitespace; trims trailing `/` only on non-root.
    assert_eq!(
        super::search_stats::normalize_command_cwd(r"C:\Project", false),
        r"C:\Project"
    );
    assert_ne!(
        super::search_stats::normalize_command_cwd(r"C:\Project", false),
        super::search_stats::normalize_command_cwd(r"C:\project", false)
    );
    assert_eq!(
        super::search_stats::normalize_command_cwd("/tmp/dir ", false),
        "/tmp/dir "
    );
    assert_eq!(super::search_stats::normalize_command_cwd("/repo///", false), "/repo");
    assert_eq!(super::search_stats::normalize_command_cwd("/", false), "/");

    // Windows strips \\?\, converts \ -> /, lowercases ASCII, preserves drive roots (c:/) and UNC shares.
    assert_eq!(
        super::search_stats::normalize_command_cwd(r"\\?\D:\Repo\Sub\", true),
        "d:/repo/sub"
    );
    assert_eq!(super::search_stats::normalize_command_cwd(r"C:\", true), "c:/");
    assert_eq!(
        super::search_stats::normalize_command_cwd(r"\\Server\Share\Dir\", true),
        "//server/share/dir"
    );

    // Prefix compatibility with `invalidate_tool_commands` (`format!("{agent_key}|")`).
    let key = super::command_cache_key("claude", "/repo/demo", Some("acc-1"));
    assert!(key.starts_with("claude|"));
}

#[test]
fn create_auto_rename_seed_aligns_agent_slash_classification_and_strips_context() {
    let tmp = tempfile::tempdir().unwrap();
    let (base, home, repo) = (
        tmp.path().join("yi-base"),
        tmp.path().join("home"),
        tmp.path().join("repo"),
    );
    std::fs::create_dir_all(&base).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(repo.join(".claude/skills/clear")).unwrap();
    std::fs::write(
        repo.join(".claude/skills/clear/SKILL.md"),
        "---\nname: clear\ndescription: Colliding clear skill\n---\n",
    )
    .unwrap();
    std::fs::create_dir_all(repo.join(".claude/skills/review-pr")).unwrap();
    std::fs::write(
        repo.join(".claude/skills/review-pr/SKILL.md"),
        "---\nname: review-pr\ndescription: Review PR\n---\n",
    )
    .unwrap();

    let accounts = Arc::new(crate::accounts::test_manager(base, home));
    let settings = DaemonSettings::default();
    let hub = Hub::with_accounts(Store::open_memory().unwrap(), settings.clone(), accounts);
    let claude = hub.agents.resolve(&AgentId::builtin("claude"), &settings).unwrap();
    let codex = hub.agents.resolve(&AgentId::builtin("codex"), &settings).unwrap();
    let cwd = repo.to_string_lossy().into_owned();

    // 1. Explicit title (including attachedNote title) always wins over prompt.
    assert_eq!(
        hub.derive_create_auto_rename_seed(
            Some("My Note Title"),
            Some("/subagent ignored"),
            SessionMode::Structured,
            Some(claude.as_ref()),
            &cwd,
            None,
            None,
        ),
        Some("My Note Title".into())
    );

    // 2. `/subagent <task>` strips prefix and strips `<yi-context>` blocks; bare `/subagent` returns None.
    assert_eq!(
        hub.derive_create_auto_rename_seed(
            None,
            Some("/subagent Fix login timeout\n\n<yi-context kind=\"note\" path=\"spec.md\" lines=\"1-3\">\nsecret context\n</yi-context>"),
            SessionMode::Structured,
            Some(claude.as_ref()),
            &cwd,
            None,
            None,
        ),
        Some("Fix login timeout".into())
    );
    assert_eq!(
        hub.derive_create_auto_rename_seed(
            None,
            Some("/subagent   "),
            SessionMode::Structured,
            Some(claude.as_ref()),
            &cwd,
            None,
            None,
        ),
        None
    );

    // 3. Codex-specific control slashes (`/review`, `/init`) are skipped; permanent `/clear` stays control even with a local `clear` skill!
    assert_eq!(
        hub.derive_create_auto_rename_seed(
            None,
            Some("/review"),
            SessionMode::Structured,
            Some(codex.as_ref()),
            &cwd,
            None,
            None,
        ),
        None
    );
    assert_eq!(
        hub.derive_create_auto_rename_seed(
            None,
            Some("/init"),
            SessionMode::Structured,
            Some(codex.as_ref()),
            &cwd,
            None,
            None,
        ),
        None
    );
    assert_eq!(
        hub.derive_create_auto_rename_seed(
            None,
            Some("/clear"),
            SessionMode::Structured,
            Some(claude.as_ref()),
            &cwd,
            None,
            None,
        ),
        None
    );

    // 4. Local skill `/review-pr` is NOT a control slash and keeps its seed.
    assert_eq!(
        hub.derive_create_auto_rename_seed(
            None,
            Some("/review-pr #42"),
            SessionMode::Structured,
            Some(claude.as_ref()),
            &cwd,
            None,
            None,
        ),
        Some("/review-pr #42".into())
    );

    // 4b. Local SKILL.md sharing a name with a persisted built-in meta command (`kind: None`, e.g.
    // `status`) must still be classified as a skill when memory cache is cold (matching
    // `skills::merge_cold_commands` and `Hub::is_skill_invocation`).
    std::fs::create_dir_all(repo.join(".claude/skills/status")).unwrap();
    std::fs::write(
        repo.join(".claude/skills/status/SKILL.md"),
        "---\nname: status\ndescription: Custom status skill\n---\nSummarize status.\n",
    )
    .unwrap();
    hub.store
        .save_tool_commands(
            "claude",
            &[SlashCommand {
                name: "status".into(),
                description: "Built-in status".into(),
                hint: String::new(),
                kind: None,
                display_name: None,
                scope: None,
            }],
            crate::store::CommandCacheSource::Probe,
        )
        .unwrap();
    assert!(
        hub.is_skill_name_for_draft(claude.as_ref(), &cwd, None, None, "status"),
        "local SKILL.md must override persisted built-in command of the same name"
    );
    assert_eq!(
        hub.derive_create_auto_rename_seed(
            None,
            Some("/status check billing"),
            SessionMode::Structured,
            Some(claude.as_ref()),
            &cwd,
            None,
            None,
        ),
        Some("/status check billing".into())
    );

    // 5. `<yi-context>` followed by `/subagent` must NOT be misidentified as a leading console command.
    assert_eq!(
        hub.derive_create_auto_rename_seed(
            None,
            Some("<yi-context kind=\"code\" path=\"a.rs\" lines=\"1-1\">\nfn a(){}\n</yi-context>\n\n/subagent literal text"),
            SessionMode::Structured,
            Some(claude.as_ref()),
            &cwd,
            None,
            None,
        ),
        Some("/subagent literal text".into())
    );
}
