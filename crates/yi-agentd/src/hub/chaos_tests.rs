//! Deterministic seeded chaos tests for core `Hub` state-machine invariants:
//! - Invariant 1: Generation fencing & process-status bijection across concurrent lifecycle races.
//! - Invariant 2: Sequence monotonicity & clean transient-state recovery across crashes, `/clear`,
//!   `rewind`, and `Hub::restore()`.

use super::*;
use std::sync::Barrier;

/// Deterministic, zero-dependency 64-bit PRNG (`SplitMix64`).
/// Every test prints the failing seed and step so any regression is 100% reproducible.
struct SplitMix64(u64);

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_add(0x9e37_79b9_7f4a_7c15))
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn next_usize(&mut self, bound: usize) -> usize {
        debug_assert!(bound > 0);
        (self.next_u64() % (bound as u64)) as usize
    }

    fn next_range_u64(&mut self, lo: u64, hi_excl: u64) -> u64 {
        debug_assert!(lo < hi_excl);
        lo + (self.next_u64() % (hi_excl - lo))
    }

    fn next_bool(&mut self) -> bool {
        (self.next_u64() & 1) == 1
    }
}

fn chaos_settings() -> DaemonSettings {
    let mut settings = DaemonSettings {
        session_auto_rename: Some(false),
        ..Default::default()
    };
    settings.memory.enabled = false;
    test_stub_agent_binaries(&mut settings);
    settings
}

/// Select a registered structured AI agent dynamically from `AgentRegistry` without referencing
/// any concrete agent identifier, preferring one with `BypassRestartPolicy::OnEnter` so
/// permission-mode switches exercise both hot-switch and relaunch/restart-pending paths.
fn pick_structured_agent(hub: &Hub) -> (AgentId, ToolKind, &'static [&'static str]) {
    let settings = hub.settings.read().unwrap().clone();
    let agent = hub
        .agents
        .builtins()
        .iter()
        .find(|a| {
            a.legacy_tool_kind().is_some()
                && a.capabilities(&settings).bypass_restart == BypassRestartPolicy::OnEnter
                && a.permission_modes(SessionMode::Structured).len() >= 2
        })
        .or_else(|| {
            hub.agents
                .builtins()
                .iter()
                .find(|a| a.legacy_tool_kind().is_some())
        })
        .expect("AgentRegistry must provide at least one built-in structured agent");
    let id = agent.id().clone();
    let tool = agent.legacy_tool_kind().expect("built-in legacy tool kind");
    let modes = agent.permission_modes(SessionMode::Structured);
    (id, tool, modes)
}

fn mk_chaos_session(
    id: &str,
    agent_id: &AgentId,
    tool: ToolKind,
    cwd: &str,
    status: SessionStatus,
    external_id: Option<String>,
    last_seq: i64,
) -> SessionInfo {
    SessionInfo {
        id: id.to_string(),
        agent: Some(agent_id.clone()),
        tool,
        mode: SessionMode::Structured,
        cwd: cwd.to_string(),
        title: String::new(),
        title_auto: false,
        status,
        external_id,
        created_at: 1_766_480_000_000,
        updated_at: 1_766_480_000_000,
        last_process_error_at: None,
        last_seq,
        pending_permissions: 0,
        usage: Usage::default(),
        model: None,
        command: None,
        context_percent: None,
        permission_mode: Some("default".into()),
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
    }
}

fn insert_seeded_session(hub: &Hub, info: SessionInfo) -> Arc<SessionRt> {
    let id = info.id.clone();
    hub.store.save_session(&info).unwrap();
    let rt = Arc::new(new_rt(info));
    hub.sessions.lock().unwrap().insert(id, rt.clone());
    rt
}

fn drain_mock_receiver(mut rx: mpsc::UnboundedReceiver<AdapterCmd>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while let Some(cmd) = rx.recv().await {
            if matches!(cmd, AdapterCmd::Kill) {
                break;
            }
        }
    })
}

/// Continuously attaches lightweight mock adapter tasks to every held launch receiver so
/// `AdapterCmd::Kill` closes channels promptly without spawning real external binaries.
fn spawn_held_launch_drainer(
    hub: Arc<Hub>,
    stop: Arc<AtomicBool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut active: Vec<tokio::task::JoinHandle<()>> = Vec::new();
        loop {
            for rx in hub.test_take_held_launches() {
                active.push(drain_mock_receiver(rx));
            }
            active.retain(|h| !h.is_finished());
            if stop.load(Ordering::Acquire) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        for rx in hub.test_take_held_launches() {
            drop(rx);
        }
        for h in active {
            h.abort();
        }
    })
}

fn relaunch_guarded(hub: &Arc<Hub>, rt: &Arc<SessionRt>) -> Result<()> {
    let _delivery = rt.delivery_lock.lock().unwrap();
    if let Some(err) = rt.busy_transition_error() {
        return Err(err.into());
    }
    hub.relaunch(rt)
}

async fn relaunch_guarded_async(hub: &Arc<Hub>, rt: &Arc<SessionRt>) -> Result<()> {
    let hub = hub.clone();
    let rt = rt.clone();
    tokio::task::spawn_blocking(move || relaunch_guarded(&hub, &rt))
        .await
        .expect("relaunch_guarded task panicked")
}

async fn set_permission_mode_async(hub: &Arc<Hub>, sid: &str, mode: &'static str) -> Result<()> {
    let hub = hub.clone();
    let sid = sid.to_string();
    tokio::task::spawn_blocking(move || hub.set_permission_mode(&sid, mode))
        .await
        .expect("set_permission_mode task panicked")
}

fn assert_quiescent_bijection(
    hub: &Hub,
    rt: &Arc<SessionRt>,
    sid: &str,
    seed: u64,
    step: usize,
    op: &str,
) {
    if rt.deleted.load(Ordering::Acquire) {
        let has_cmd = rt.proc.lock().unwrap().cmd.is_some();
        assert!(
            !has_cmd,
            "seed={seed} step={step} ({op}): deleted session must have proc.cmd == None"
        );
        assert!(
            hub.get(sid).is_err(),
            "seed={seed} step={step} ({op}): deleted session must not remain in hub.sessions"
        );
        return;
    }

    assert!(
        hub.get(sid).is_ok(),
        "seed={seed} step={step} ({op}): live session missing from hub.sessions"
    );

    // Clone `info` and drop its lock before locking `proc` to respect Hub's strict lock hierarchy.
    let info = rt.info.lock().unwrap().clone();
    let (has_cmd, cur_gen) = {
        let proc = rt.proc.lock().unwrap();
        (proc.cmd.is_some(), proc.generation)
    };

    let live_status = matches!(
        info.status,
        SessionStatus::Starting
            | SessionStatus::Idle
            | SessionStatus::Running
            | SessionStatus::WaitingPermission
    );
    assert_eq!(
        live_status, has_cmd,
        "seed={seed} step={step} ({op}): process-status bijection violated: status={:?}, cmd.is_some()={}, gen={}",
        info.status, has_cmd, cur_gen,
    );
    if matches!(
        info.status,
        SessionStatus::Running | SessionStatus::WaitingPermission
    ) {
        assert!(
            has_cmd,
            "seed={seed} step={step} ({op}): session wedged in {:?} with proc.cmd == None (gen={cur_gen})",
            info.status,
        );
    }
}

#[derive(Default)]
struct Inv1Stats {
    stale_exit_preserved: usize,
    concurrent_races: usize,
    delete_races: usize,
}

async fn run_inv1_seed(
    seed: u64,
    base_settings: DaemonSettings,
    accounts: Arc<crate::accounts::AccountManager>,
    cwd: String,
) -> Inv1Stats {
    let mut rng = SplitMix64::new(0x11a1_0000_0000_0000u64 ^ seed);
    let hub = Hub::with_accounts(Store::open_memory().unwrap(), base_settings, accounts);
    test_hold_launches(&hub);

    let (agent_id, tool, perm_modes) = pick_structured_agent(&hub);
    let sid = format!("chaos-inv1-{seed}");
    let ext_id = if seed % 2 == 0 {
        Some(format!("ext-inv1-{seed}"))
    } else {
        None
    };
    let rt = insert_seeded_session(
        &hub,
        mk_chaos_session(&sid, &agent_id, tool, &cwd, SessionStatus::Exited, ext_id, 0),
    );

    let stop_drainer = Arc::new(AtomicBool::new(false));
    let drainer = spawn_held_launch_drainer(hub.clone(), stop_drainer.clone());

    let mut stats = Inv1Stats::default();
    let mut perm_counter: u64 = 0;
    let mut live_perms: Vec<(u64, String)> = Vec::new();

    // Seed initial live process at generation >= 1 so stale-generation tests can fence `1..cur_gen`.
    relaunch_guarded_async(&hub, &rt)
        .await
        .expect("initial relaunch must succeed");
    assert_quiescent_bijection(&hub, &rt, &sid, seed, 0, "initial_relaunch");

    for step in 1..=32usize {
        let op = rng.next_usize(12);
        let (cur_gen, has_cmd) = {
            let proc = rt.proc.lock().unwrap();
            (proc.generation, proc.cmd.is_some())
        };

        match op {
            0 => {
                // Send message (mix Auto / Queue delivery and queue=true/false)
                let queue = rng.next_bool();
                let delivery = if rng.next_bool() {
                    SendDelivery::Auto
                } else {
                    SendDelivery::Queue
                };
                let (h, s) = (hub.clone(), sid.clone());
                let text = format!("prompt-{seed}-{step}");
                let _ = tokio::task::spawn_blocking(move || {
                    h.send_with_delivery(&s, &text, vec![], queue, delivery, None, vec![], false)
                })
                .await
                .unwrap();
                assert_quiescent_bijection(&hub, &rt, &sid, seed, step, "send");
            }
            1 => {
                // Guarded relaunch (bumps generation and replaces process slot)
                let _ = relaunch_guarded_async(&hub, &rt).await;
                live_perms.clear();
                assert_quiescent_bijection(&hub, &rt, &sid, seed, step, "relaunch");
            }
            2 => {
                // Sequential stale `exited(old_gen)` fence verification
                if cur_gen < 2 {
                    let _ = relaunch_guarded_async(&hub, &rt).await;
                }
                let (pre_gen, pre_has_cmd) = {
                    let proc = rt.proc.lock().unwrap();
                    (proc.generation, proc.cmd.is_some())
                };
                let pre_status = rt.info.lock().unwrap().status;
                if pre_gen >= 2 {
                    let old_gen = rng.next_range_u64(1, pre_gen);
                    if pre_has_cmd {
                        assert!(
                            !rt.proc.lock().unwrap().clear_cmd_for_generation(old_gen),
                            "seed={seed} step={step}: clear_cmd_for_generation({old_gen}) must reject when gen={pre_gen}"
                        );
                    }
                    let err_msg = rng.next_bool().then(|| format!("stale-err-{step}"));
                    hub.exited(&sid, old_gen, err_msg, None);
                    let (post_gen, post_has_cmd) = {
                        let proc = rt.proc.lock().unwrap();
                        (proc.generation, proc.cmd.is_some())
                    };
                    let post_status = rt.info.lock().unwrap().status;
                    assert_eq!(
                        post_has_cmd, pre_has_cmd,
                        "seed={seed} step={step}: stale exited({old_gen}) mutated proc.cmd (gen={pre_gen})"
                    );
                    assert_eq!(
                        post_gen, pre_gen,
                        "seed={seed} step={step}: stale exited({old_gen}) mutated generation"
                    );
                    assert_eq!(
                        post_status, pre_status,
                        "seed={seed} step={step}: stale exited({old_gen}) mutated status"
                    );
                    if pre_has_cmd {
                        stats.stale_exit_preserved += 1;
                    }
                }
                assert_quiescent_bijection(&hub, &rt, &sid, seed, step, "stale_exited");
            }
            3 => {
                // Current generation exit (normal or error)
                if has_cmd && cur_gen >= 1 {
                    let err_msg = rng.next_bool().then(|| format!("exit-err-{step}"));
                    hub.exited(&sid, cur_gen, err_msg, None);
                    live_perms.clear();
                    let post_has_cmd = rt.proc.lock().unwrap().cmd.is_some();
                    let post_status = rt.info.lock().unwrap().status;
                    assert!(
                        !post_has_cmd,
                        "seed={seed} step={step}: matching exited({cur_gen}) must clear proc.cmd"
                    );
                    assert!(
                        matches!(post_status, SessionStatus::Exited | SessionStatus::Error),
                        "seed={seed} step={step}: matching exited({cur_gen}) must transition to Exited/Error, got {:?}",
                        post_status
                    );
                }
                assert_quiescent_bijection(&hub, &rt, &sid, seed, step, "current_exited");
            }
            4 => {
                // Live adapter events on current generation (PermissionRequest / PermissionResolved / TurnEnd / AssistantText)
                if has_cmd && cur_gen >= 1 {
                    live_perms.retain(|(g, _)| *g == cur_gen);
                    match rng.next_usize(4) {
                        0 => {
                            perm_counter += 1;
                            let req_id = format!("req-{seed}-{perm_counter}");
                            hub.emit(
                                &sid,
                                cur_gen,
                                EventBody::PermissionRequest {
                                    request_id: req_id.clone(),
                                    tool_name: "Bash".into(),
                                    title: format!("cmd-{perm_counter}"),
                                    title_detail: None,
                                    input: json!({ "command": "echo hi" }),
                                    options: vec![PermissionOption {
                                        id: "allow_once".into(),
                                        label: "Allow".into(),
                                        kind: "allow_once".into(),
                                        label_key: None,
                                    }],
                                    questions: vec![],
                                },
                            );
                            live_perms.push((cur_gen, req_id));
                        }
                        1 => {
                            if let Some((g, req_id)) = live_perms.pop() {
                                hub.emit(
                                    &sid,
                                    g,
                                    EventBody::PermissionResolved {
                                        request_id: req_id,
                                        option_id: "allow_once".into(),
                                        answers: vec![],
                                    },
                                );
                            } else {
                                hub.emit(
                                    &sid,
                                    cur_gen,
                                    EventBody::AssistantText {
                                        id: format!("txt-{step}"),
                                        text: format!("reply-{step}"),
                                    },
                                );
                            }
                        }
                        2 => {
                            hub.emit(
                                &sid,
                                cur_gen,
                                EventBody::TurnEnd {
                                    stop_reason: Some("end_turn".into()),
                                    model: None,
                                },
                            );
                        }
                        _ => {
                            hub.emit(
                                &sid,
                                cur_gen,
                                EventBody::AssistantText {
                                    id: format!("txt-{step}"),
                                    text: format!("reply-{step}"),
                                },
                            );
                        }
                    }
                }
                assert_quiescent_bijection(&hub, &rt, &sid, seed, step, "adapter_emit");
            }
            5 => {
                let _ = hub.interrupt(&sid);
                assert_quiescent_bijection(&hub, &rt, &sid, seed, step, "interrupt");
            }
            6 => {
                let mode = perm_modes[rng.next_usize(perm_modes.len())];
                let _ = set_permission_mode_async(&hub, &sid, mode).await;
                assert_quiescent_bijection(&hub, &rt, &sid, seed, step, "set_permission_mode");
            }
            7 => {
                let _ = hub.clear(&sid).await;
                live_perms.clear();
                assert_quiescent_bijection(&hub, &rt, &sid, seed, step, "clear");
            }
            8 => {
                // Concurrent `tokio::join!`: stale `exited(old_gen)` racing with relaunch/send/clear/interrupt/set_permission_mode
                if cur_gen < 2 {
                    let _ = relaunch_guarded_async(&hub, &rt).await;
                }
                let (pre_gen, pre_has_cmd) = {
                    let proc = rt.proc.lock().unwrap();
                    (proc.generation, proc.cmd.is_some())
                };
                if pre_gen >= 2 {
                    let old_gen = rng.next_range_u64(1, pre_gen);
                    let partner = rng.next_usize(5);
                    let err_msg = rng.next_bool().then(|| format!("race-stale-{step}"));
                    stats.concurrent_races += 1;

                    match partner {
                        0 => {
                            // Stale exited vs relaunch
                            let b = Arc::new(Barrier::new(2));
                            let (h1, s1, b1) = (hub.clone(), sid.clone(), b.clone());
                            let (h2, r2, b2) = (hub.clone(), rt.clone(), b);
                            let t1 = tokio::task::spawn_blocking(move || {
                                b1.wait();
                                h1.exited(&s1, old_gen, err_msg, None);
                            });
                            let t2 = tokio::task::spawn_blocking(move || {
                                b2.wait();
                                let _ = relaunch_guarded(&h2, &r2);
                            });
                            let (r1, r2) = tokio::join!(t1, t2);
                            r1.unwrap();
                            r2.unwrap();
                            live_perms.clear();
                            let proc = rt.proc.lock().unwrap();
                            assert!(
                                proc.cmd.is_some() && proc.generation > old_gen,
                                "seed={seed} step={step}: stale exited({old_gen}) clobbered relaunch (gen={})",
                                proc.generation
                            );
                            stats.stale_exit_preserved += 1;
                        }
                        1 => {
                            // Stale exited vs send
                            let b = Arc::new(Barrier::new(2));
                            let (h1, s1, b1) = (hub.clone(), sid.clone(), b.clone());
                            let (h2, s2, b2) = (hub.clone(), sid.clone(), b);
                            let t1 = tokio::task::spawn_blocking(move || {
                                b1.wait();
                                h1.exited(&s1, old_gen, err_msg, None);
                            });
                            let t2 = tokio::task::spawn_blocking(move || {
                                b2.wait();
                                let _ = h2.send(&s2, &format!("race-send-{step}"), vec![], true, None);
                            });
                            let (r1, r2) = tokio::join!(t1, t2);
                            r1.unwrap();
                            r2.unwrap();
                            let proc = rt.proc.lock().unwrap();
                            assert!(
                                proc.cmd.is_some() && proc.generation > old_gen,
                                "seed={seed} step={step}: stale exited({old_gen}) cleared proc.cmd during send (gen={})",
                                proc.generation
                            );
                            stats.stale_exit_preserved += 1;
                        }
                        2 => {
                            // Stale exited vs async clear
                            let (h1, s1) = (hub.clone(), sid.clone());
                            let t1 = tokio::task::spawn_blocking(move || {
                                h1.exited(&s1, old_gen, err_msg, None);
                            });
                            let (r1, clear_res) = tokio::join!(t1, hub.clear(&sid));
                            r1.unwrap();
                            let _ = clear_res;
                            live_perms.clear();
                            assert!(rt.proc.lock().unwrap().cmd.is_none());
                        }
                        3 => {
                            // Stale exited vs interrupt
                            let b = Arc::new(Barrier::new(2));
                            let (h1, s1, b1) = (hub.clone(), sid.clone(), b.clone());
                            let (h2, s2, b2) = (hub.clone(), sid.clone(), b);
                            let t1 = tokio::task::spawn_blocking(move || {
                                b1.wait();
                                h1.exited(&s1, old_gen, err_msg, None);
                            });
                            let t2 = tokio::task::spawn_blocking(move || {
                                b2.wait();
                                let _ = h2.interrupt(&s2);
                            });
                            let (r1, r2) = tokio::join!(t1, t2);
                            r1.unwrap();
                            r2.unwrap();
                            if pre_has_cmd {
                                assert!(
                                    rt.proc.lock().unwrap().cmd.is_some(),
                                    "seed={seed} step={step}: stale exited({old_gen}) cleared live proc.cmd during interrupt"
                                );
                                stats.stale_exit_preserved += 1;
                            }
                        }
                        _ => {
                            // Stale exited vs set_permission_mode
                            let mode = perm_modes[rng.next_usize(perm_modes.len())];
                            let b = Arc::new(Barrier::new(2));
                            let (h1, s1, b1) = (hub.clone(), sid.clone(), b.clone());
                            let (h2, s2, b2) = (hub.clone(), sid.clone(), b);
                            let t1 = tokio::task::spawn_blocking(move || {
                                b1.wait();
                                h1.exited(&s1, old_gen, err_msg, None);
                            });
                            let t2 = tokio::task::spawn_blocking(move || {
                                b2.wait();
                                let _ = h2.set_permission_mode(&s2, mode);
                            });
                            let (r1, r2) = tokio::join!(t1, t2);
                            r1.unwrap();
                            r2.unwrap();
                            if pre_has_cmd {
                                assert!(
                                    rt.proc.lock().unwrap().cmd.is_some(),
                                    "seed={seed} step={step}: stale exited({old_gen}) cleared live proc.cmd during set_permission_mode"
                                );
                                stats.stale_exit_preserved += 1;
                            }
                        }
                    }
                }
                assert_quiescent_bijection(&hub, &rt, &sid, seed, step, "race_stale_exited");
            }
            9 => {
                // Concurrent `tokio::join!`: current-gen `exited(cur_gen)` racing with relaunch/send/clear/interrupt/set_permission_mode
                if !has_cmd || cur_gen == 0 {
                    let _ = relaunch_guarded_async(&hub, &rt).await;
                }
                let live_gen = rt.proc.lock().unwrap().generation;
                let partner = rng.next_usize(5);
                let err_msg = rng.next_bool().then(|| format!("race-cur-{step}"));
                stats.concurrent_races += 1;

                match partner {
                    0 => {
                        let b = Arc::new(Barrier::new(2));
                        let (h1, s1, b1) = (hub.clone(), sid.clone(), b.clone());
                        let (h2, r2, b2) = (hub.clone(), rt.clone(), b);
                        let t1 = tokio::task::spawn_blocking(move || {
                            b1.wait();
                            h1.exited(&s1, live_gen, err_msg, None);
                        });
                        let t2 = tokio::task::spawn_blocking(move || {
                            b2.wait();
                            let _ = relaunch_guarded(&h2, &r2);
                        });
                        let (r1, r2) = tokio::join!(t1, t2);
                        r1.unwrap();
                        r2.unwrap();
                        live_perms.clear();
                        let proc = rt.proc.lock().unwrap();
                        assert!(
                            proc.cmd.is_some() && proc.generation > live_gen,
                            "seed={seed} step={step}: exited({live_gen}) racing with relaunch lost replacement cmd (gen={})",
                            proc.generation
                        );
                    }
                    1 => {
                        let b = Arc::new(Barrier::new(2));
                        let (h1, s1, b1) = (hub.clone(), sid.clone(), b.clone());
                        let (h2, s2, b2) = (hub.clone(), sid.clone(), b);
                        let t1 = tokio::task::spawn_blocking(move || {
                            b1.wait();
                            h1.exited(&s1, live_gen, err_msg, None);
                        });
                        let t2 = tokio::task::spawn_blocking(move || {
                            b2.wait();
                            let _ = h2.send(&s2, &format!("cur-exit-send-{step}"), vec![], true, None);
                        });
                        let (r1, r2) = tokio::join!(t1, t2);
                        r1.unwrap();
                        r2.unwrap();
                        live_perms.clear();
                    }
                    2 => {
                        let (h1, s1) = (hub.clone(), sid.clone());
                        let t1 = tokio::task::spawn_blocking(move || {
                            h1.exited(&s1, live_gen, err_msg, None);
                        });
                        let (r1, clear_res) = tokio::join!(t1, hub.clear(&sid));
                        r1.unwrap();
                        let _ = clear_res;
                        live_perms.clear();
                        assert!(rt.proc.lock().unwrap().cmd.is_none());
                    }
                    3 => {
                        let b = Arc::new(Barrier::new(2));
                        let (h1, s1, b1) = (hub.clone(), sid.clone(), b.clone());
                        let (h2, s2, b2) = (hub.clone(), sid.clone(), b);
                        let t1 = tokio::task::spawn_blocking(move || {
                            b1.wait();
                            h1.exited(&s1, live_gen, err_msg, None);
                        });
                        let t2 = tokio::task::spawn_blocking(move || {
                            b2.wait();
                            let _ = h2.interrupt(&s2);
                        });
                        let (r1, r2) = tokio::join!(t1, t2);
                        r1.unwrap();
                        r2.unwrap();
                        live_perms.clear();
                    }
                    _ => {
                        let mode = perm_modes[rng.next_usize(perm_modes.len())];
                        let b = Arc::new(Barrier::new(2));
                        let (h1, s1, b1) = (hub.clone(), sid.clone(), b.clone());
                        let (h2, s2, b2) = (hub.clone(), sid.clone(), b);
                        let t1 = tokio::task::spawn_blocking(move || {
                            b1.wait();
                            h1.exited(&s1, live_gen, err_msg, None);
                        });
                        let t2 = tokio::task::spawn_blocking(move || {
                            b2.wait();
                            let _ = h2.set_permission_mode(&s2, mode);
                        });
                        let (r1, r2) = tokio::join!(t1, t2);
                        r1.unwrap();
                        r2.unwrap();
                        live_perms.clear();
                    }
                }
                assert_quiescent_bijection(&hub, &rt, &sid, seed, step, "race_current_exited");
            }
            10 => {
                // Concurrent `tokio::join!`: `send` racing with `clear` / `set_permission_mode` / `interrupt`
                stats.concurrent_races += 1;
                match rng.next_usize(3) {
                    0 => {
                        let (h1, s1) = (hub.clone(), sid.clone());
                        let t1 = tokio::task::spawn_blocking(move || {
                            let _ = h1.send(&s1, &format!("clear-send-{step}"), vec![], true, None);
                        });
                        let (r1, clear_res) = tokio::join!(t1, hub.clear(&sid));
                        r1.unwrap();
                        let _ = clear_res;
                        live_perms.clear();
                    }
                    1 => {
                        let mode = perm_modes[rng.next_usize(perm_modes.len())];
                        let b = Arc::new(Barrier::new(2));
                        let (h1, s1, b1) = (hub.clone(), sid.clone(), b.clone());
                        let (h2, s2, b2) = (hub.clone(), sid.clone(), b);
                        let t1 = tokio::task::spawn_blocking(move || {
                            b1.wait();
                            let _ = h1.send(&s1, &format!("perm-send-{step}"), vec![], true, None);
                        });
                        let t2 = tokio::task::spawn_blocking(move || {
                            b2.wait();
                            let _ = h2.set_permission_mode(&s2, mode);
                        });
                        let (r1, r2) = tokio::join!(t1, t2);
                        r1.unwrap();
                        r2.unwrap();
                    }
                    _ => {
                        let b = Arc::new(Barrier::new(2));
                        let (h1, s1, b1) = (hub.clone(), sid.clone(), b.clone());
                        let (h2, s2, b2) = (hub.clone(), sid.clone(), b);
                        let t1 = tokio::task::spawn_blocking(move || {
                            b1.wait();
                            let _ = h1.send(&s1, &format!("int-send-{step}"), vec![], true, None);
                        });
                        let t2 = tokio::task::spawn_blocking(move || {
                            b2.wait();
                            let _ = h2.interrupt(&s2);
                        });
                        let (r1, r2) = tokio::join!(t1, t2);
                        r1.unwrap();
                        r2.unwrap();
                    }
                }
                assert_quiescent_bijection(&hub, &rt, &sid, seed, step, "race_send_partner");
            }
            _ => {
                // Concurrent `tokio::join!`: `set_permission_mode` racing with `clear`
                stats.concurrent_races += 1;
                let mode = perm_modes[rng.next_usize(perm_modes.len())];
                let (h1, s1) = (hub.clone(), sid.clone());
                let t1 = tokio::task::spawn_blocking(move || {
                    let _ = h1.set_permission_mode(&s1, mode);
                });
                let (r1, clear_res) = tokio::join!(t1, hub.clear(&sid));
                r1.unwrap();
                let _ = clear_res;
                live_perms.clear();
                assert_quiescent_bijection(&hub, &rt, &sid, seed, step, "race_perm_clear");
            }
        }
    }

    // Final concurrent DELETE race: race `hub.delete` against another lifecycle operation.
    let pre_del_gen = rt.proc.lock().unwrap().generation;
    let del_partner = rng.next_usize(6);
    stats.delete_races += 1;
    match del_partner {
        0 => {
            // delete vs relaunch
            let b = Arc::new(Barrier::new(2));
            let (h1, s1, b1) = (hub.clone(), sid.clone(), b.clone());
            let (h2, r2, b2) = (hub.clone(), rt.clone(), b);
            let t1 = tokio::task::spawn_blocking(move || {
                b1.wait();
                let _ = h1.delete(&s1);
            });
            let t2 = tokio::task::spawn_blocking(move || {
                b2.wait();
                let _ = relaunch_guarded(&h2, &r2);
            });
            let (r1, r2) = tokio::join!(t1, t2);
            r1.unwrap();
            r2.unwrap();
        }
        1 => {
            // delete vs send
            let b = Arc::new(Barrier::new(2));
            let (h1, s1, b1) = (hub.clone(), sid.clone(), b.clone());
            let (h2, s2, b2) = (hub.clone(), sid.clone(), b);
            let t1 = tokio::task::spawn_blocking(move || {
                b1.wait();
                let _ = h1.delete(&s1);
            });
            let t2 = tokio::task::spawn_blocking(move || {
                b2.wait();
                let _ = h2.send(&s2, "race-delete-send", vec![], true, None);
            });
            let (r1, r2) = tokio::join!(t1, t2);
            r1.unwrap();
            r2.unwrap();
        }
        2 => {
            // delete vs async clear
            let (h1, s1) = (hub.clone(), sid.clone());
            let t1 = tokio::task::spawn_blocking(move || {
                let _ = h1.delete(&s1);
            });
            let (r1, clear_res) = tokio::join!(t1, hub.clear(&sid));
            r1.unwrap();
            let _ = clear_res;
        }
        3 => {
            // delete vs exited(cur_gen)
            let b = Arc::new(Barrier::new(2));
            let (h1, s1, b1) = (hub.clone(), sid.clone(), b.clone());
            let (h2, s2, b2) = (hub.clone(), sid.clone(), b);
            let t1 = tokio::task::spawn_blocking(move || {
                b1.wait();
                let _ = h1.delete(&s1);
            });
            let t2 = tokio::task::spawn_blocking(move || {
                b2.wait();
                h2.exited(&s2, pre_del_gen.max(1), Some("race-del-exit".into()), None);
            });
            let (r1, r2) = tokio::join!(t1, t2);
            r1.unwrap();
            r2.unwrap();
        }
        4 => {
            // delete vs set_permission_mode
            let mode = perm_modes[rng.next_usize(perm_modes.len())];
            let b = Arc::new(Barrier::new(2));
            let (h1, s1, b1) = (hub.clone(), sid.clone(), b.clone());
            let (h2, s2, b2) = (hub.clone(), sid.clone(), b);
            let t1 = tokio::task::spawn_blocking(move || {
                b1.wait();
                let _ = h1.delete(&s1);
            });
            let t2 = tokio::task::spawn_blocking(move || {
                b2.wait();
                let _ = h2.set_permission_mode(&s2, mode);
            });
            let (r1, r2) = tokio::join!(t1, t2);
            r1.unwrap();
            r2.unwrap();
        }
        _ => {
            // delete vs interrupt
            let b = Arc::new(Barrier::new(2));
            let (h1, s1, b1) = (hub.clone(), sid.clone(), b.clone());
            let (h2, s2, b2) = (hub.clone(), sid.clone(), b);
            let t1 = tokio::task::spawn_blocking(move || {
                b1.wait();
                let _ = h1.delete(&s1);
            });
            let t2 = tokio::task::spawn_blocking(move || {
                b2.wait();
                let _ = h2.interrupt(&s2);
            });
            let (r1, r2) = tokio::join!(t1, t2);
            r1.unwrap();
            r2.unwrap();
        }
    }

    assert!(
        rt.deleted.load(Ordering::Acquire),
        "seed={seed}: rt.deleted must be true after delete race"
    );
    assert_quiescent_bijection(&hub, &rt, &sid, seed, 33, "after_delete_race");

    // Post-delete resurrection checks: no subsequent call may reinstall `proc.cmd` or resurrect `sid`.
    hub.exited(&sid, pre_del_gen.max(1), Some("late-after-del".into()), None);
    let _ = hub.send(&sid, "post-delete", vec![], true, None);
    let _ = relaunch_guarded_async(&hub, &rt).await;
    let _ = hub.clear(&sid).await;
    let _ = hub.interrupt(&sid);
    assert_quiescent_bijection(&hub, &rt, &sid, seed, 34, "post_delete_resurrection_guard");

    stop_drainer.store(true, Ordering::Release);
    let _ = drainer.await;
    stats
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chaos_hub_generation_fencing_and_process_status_bijection() {
    let tmp = tempfile::tempdir().unwrap();
    let accounts = Arc::new(crate::accounts::test_manager(
        tmp.path().join("base"),
        tmp.path().join("home"),
    ));
    let base_settings = chaos_settings();
    let cwd = tmp.path().display().to_string();

    const SEEDS: u64 = 48;
    const MAX_CONCURRENCY: usize = 8;

    let mut total = Inv1Stats::default();
    let mut join_set = tokio::task::JoinSet::new();
    for seed in 0..SEEDS {
        let s = base_settings.clone();
        let a = accounts.clone();
        let c = cwd.clone();
        join_set.spawn(async move { run_inv1_seed(seed, s, a, c).await });
        if join_set.len() >= MAX_CONCURRENCY {
            let st = join_set.join_next().await.unwrap().unwrap();
            total.stale_exit_preserved += st.stale_exit_preserved;
            total.concurrent_races += st.concurrent_races;
            total.delete_races += st.delete_races;
        }
    }
    while let Some(res) = join_set.join_next().await {
        let st = res.unwrap();
        total.stale_exit_preserved += st.stale_exit_preserved;
        total.concurrent_races += st.concurrent_races;
        total.delete_races += st.delete_races;
    }

    assert!(
        total.stale_exit_preserved > 0,
        "chaos suite must exercise stale-generation fencing"
    );
    assert!(
        total.concurrent_races > 0,
        "chaos suite must exercise concurrent lifecycle races"
    );
    assert_eq!(total.delete_races, SEEDS as usize);
}

// ---------- Invariant 2: Sequence Monotonicity Across Crash, /clear, rewind, and Hub::restore() ----------

fn dirty_session_for_crash(
    hub: &Hub,
    sid: &str,
    rng: &mut SplitMix64,
    step: usize,
) {
    let rt = hub.get(sid).unwrap();
    let mut info = rt.info.lock().unwrap().clone();
    let status = match rng.next_usize(5) {
        0 => SessionStatus::Running,
        1 => SessionStatus::WaitingPermission,
        2 => SessionStatus::Starting,
        3 => SessionStatus::Idle,
        _ => SessionStatus::Exited,
    };
    info.status = status;
    if rng.next_bool() || status == SessionStatus::WaitingPermission {
        info.pending_permissions = 1;
        info.pending = Some(PendingBrief {
            request_id: format!("dirty-req-{step}"),
            tool_name: "Bash".into(),
            title: format!("run-{step}"),
            title_detail: None,
            detail: Some(format!("echo {step}")),
            detail_kind: Some("command".into()),
            at: 1_766_480_000_000 + (step as i64) * 100,
            question: false,
            options: vec![],
        });
    }
    if rng.next_bool() {
        info.background_tasks = vec![BackgroundTask {
            id: format!("bg-{step}"),
            kind: "local_bash".into(),
            description: format!("bg-job-{step}"),
            started_at: 1_766_480_000_000 + (step as i64) * 100,
            output_file: None,
            unstoppable: false,
            ..Default::default()
        }];
    }
    if rng.next_bool() || matches!(status, SessionStatus::Running | SessionStatus::WaitingPermission) {
        info.turn = Some(TurnInfo {
            started_at: 1_766_480_000_000 + (step as i64) * 100,
            ended_at: None,
            files_changed: (step % 5) as u32,
            activity: Some(TurnActivity {
                name: "Edit".into(),
                title: format!("file-{step}.rs"),
                at: 1_766_480_000_050 + (step as i64) * 100,
            }),
            rejected: None,
        });
    }
    *rt.info.lock().unwrap() = info.clone();
    hub.store.save_session(&info).unwrap();
}

fn prepare_companion_starting_sessions(
    hub: &Hub,
    agent_id: &AgentId,
    tool: ToolKind,
    cwd: &str,
    empty_sid: &str,
    status_only_sid: &str,
    open_turn_sid: &str,
) {
    // 1) Empty Starting session (last_seq == 0 && turn.is_none()): must NEVER be flagged interrupted.
    let empty = mk_chaos_session(
        empty_sid,
        agent_id,
        tool,
        cwd,
        SessionStatus::Starting,
        None,
        0,
    );
    hub.store.delete_events(empty_sid).unwrap();
    hub.store.save_session(&empty).unwrap();

    // 2) Starting session with only persisted Status::Starting (last_seq == 1 && turn.is_none()): must NEVER be flagged interrupted.
    let status_only = mk_chaos_session(
        status_only_sid,
        agent_id,
        tool,
        cwd,
        SessionStatus::Starting,
        None,
        1,
    );
    hub.store.delete_events(status_only_sid).unwrap();
    hub.store
        .append_event(
            status_only_sid,
            &Event {
                seq: 1,
                ts: 1_766_480_000_010,
                body: EventBody::Status {
                    status: SessionStatus::Starting,
                    message: None,
                    detail: None,
                },
            },
        )
        .unwrap();
    hub.store.save_session(&status_only).unwrap();

    // 3) Starting session with an active open turn + dirty transient fields: MUST be flagged interrupted and sanitized before SQLite save.
    let mut open_turn = mk_chaos_session(
        open_turn_sid,
        agent_id,
        tool,
        cwd,
        SessionStatus::Starting,
        None,
        2,
    );
    open_turn.pending_permissions = 1;
    open_turn.pending = Some(PendingBrief {
        request_id: "start-req".into(),
        tool_name: "Bash".into(),
        title: "start".into(),
        title_detail: None,
        detail: Some("ls".into()),
        detail_kind: Some("command".into()),
        at: 1_766_480_000_020,
        question: false,
        options: vec![],
    });
    open_turn.background_tasks = vec![BackgroundTask {
        id: "start-bg".into(),
        kind: "local_bash".into(),
        description: "watch".into(),
        started_at: 1_766_480_000_020,
        output_file: None,
        unstoppable: false,
        ..Default::default()
    }];
    open_turn.turn = Some(TurnInfo {
        started_at: 1_766_480_000_020,
        ended_at: None,
        files_changed: 1,
        activity: Some(TurnActivity {
            name: "Bash".into(),
            title: "build".into(),
            at: 1_766_480_000_030,
        }),
        rejected: None,
    });
    hub.store.delete_events(open_turn_sid).unwrap();
    hub.store.save_session(&open_turn).unwrap();
}

#[allow(clippy::too_many_arguments)]
fn crash_and_verify_restore(
    old_hub: Arc<Hub>,
    db_path: &Path,
    base_settings: &DaemonSettings,
    accounts: &Arc<crate::accounts::AccountManager>,
    agent_id: &AgentId,
    tool: ToolKind,
    cwd: &str,
    main_sid: &str,
    empty_sid: &str,
    status_only_sid: &str,
    open_turn_sid: &str,
    high_water_seq: &mut i64,
    seed: u64,
    step: usize,
    reason: &str,
) -> Arc<Hub> {
    let pre_crash_last_seq = old_hub.info(main_sid).unwrap().last_seq;
    assert!(
        pre_crash_last_seq >= *high_water_seq,
        "seed={seed} step={step} ({reason}): pre_crash_last_seq {pre_crash_last_seq} < high_water {}",
        *high_water_seq
    );
    *high_water_seq = pre_crash_last_seq;

    prepare_companion_starting_sessions(
        &old_hub,
        agent_id,
        tool,
        cwd,
        empty_sid,
        status_only_sid,
        open_turn_sid,
    );

    // Explicitly close and drop the old Hub before reopening SQLite so WAL/read handles are released cleanly.
    old_hub.store.close_readers();
    drop(old_hub);

    let store = Store::open(db_path).expect("reopen temp sqlite store");
    let hub = Hub::with_accounts(store, base_settings.clone(), accounts.clone());
    test_hold_launches(&hub);

    let restored = hub.info(main_sid).unwrap();
    assert!(
        restored.last_seq >= pre_crash_last_seq,
        "seed={seed} step={step} ({reason}): restored.last_seq {} regressed below pre_crash_last_seq {}",
        restored.last_seq,
        pre_crash_last_seq
    );

    // Verify strictly increasing, duplicate-free persisted event sequences in SQLite.
    let evs = hub.backlog(main_sid, 0).unwrap();
    for pair in evs.windows(2) {
        assert!(
            pair[0].seq < pair[1].seq,
            "seed={seed} step={step} ({reason}): duplicate or non-monotonic seq in SQLite: {} then {}",
            pair[0].seq,
            pair[1].seq
        );
    }
    if let Some(last_ev) = evs.last() {
        assert!(
            last_ev.seq <= restored.last_seq,
            "seed={seed} step={step} ({reason}): SQLite event seq {} exceeds restored.last_seq {}",
            last_ev.seq,
            restored.last_seq
        );
    }

    // Subsequent emit after restore MUST allocate strictly > restored.last_seq with zero duplicates.
    let probe_seq = hub.emit_returning_seq(
        main_sid,
        0,
        EventBody::System {
            text: format!("post-restore-{seed}-{step}"),
            detail: None,
        },
    );
    assert!(
        probe_seq > restored.last_seq,
        "seed={seed} step={step} ({reason}): post-restore emit allocated seq {} <= restored.last_seq {}",
        probe_seq,
        restored.last_seq
    );
    let evs_after = hub.backlog(main_sid, 0).unwrap();
    for pair in evs_after.windows(2) {
        assert!(
            pair[0].seq < pair[1].seq,
            "seed={seed} step={step} ({reason}): duplicate seq after post-restore emit: {} then {}",
            pair[0].seq,
            pair[1].seq
        );
    }
    assert_eq!(
        evs_after.last().map(|e| e.seq),
        Some(probe_seq),
        "seed={seed} step={step} ({reason}): post-restore event must be tail of SQLite log"
    );
    *high_water_seq = probe_seq;

    // Inspect persisted SQLite `sessions` directly: ZERO stale pending, background_tasks, or open turns!
    let persisted = hub.store.load_sessions().unwrap();
    assert!(
        persisted.iter().any(|s| s.id == main_sid),
        "seed={seed} step={step} ({reason}): main session missing from SQLite after restore"
    );
    for ps in &persisted {
        assert!(
            ps.pending.is_none(),
            "seed={seed} step={step} ({reason}): persisted session {} retained stale pending after restore",
            ps.id
        );
        assert_eq!(
            ps.pending_permissions, 0,
            "seed={seed} step={step} ({reason}): persisted session {} retained pending_permissions={} after restore",
            ps.id, ps.pending_permissions
        );
        assert!(
            ps.background_tasks.is_empty(),
            "seed={seed} step={step} ({reason}): persisted session {} retained {} background_tasks after restore",
            ps.id,
            ps.background_tasks.len()
        );
        assert!(
            !ps.turn.as_ref().is_some_and(|t| t.ended_at.is_none()),
            "seed={seed} step={step} ({reason}): persisted session {} retained unclosed turn after restore",
            ps.id
        );
        assert!(
            !ps.turn.as_ref().is_some_and(|t| t.activity.is_some()),
            "seed={seed} step={step} ({reason}): persisted session {} retained turn.activity after restore",
            ps.id
        );
        assert_eq!(
            ps.status,
            SessionStatus::Exited,
            "seed={seed} step={step} ({reason}): persisted process session {} must be Exited after restore",
            ps.id
        );
    }

    // Empty Starting session (`last_seq == 0 && turn.is_none()`) is NEVER falsely flagged `restart_interrupted`.
    let empty_info = hub.info(empty_sid).unwrap();
    assert!(
        !empty_info.restart_interrupted,
        "seed={seed} step={step} ({reason}): empty Starting session falsely flagged restart_interrupted"
    );
    assert!(
        hub.backlog(empty_sid, 0).unwrap().is_empty(),
        "seed={seed} step={step} ({reason}): empty Starting session must not emit Interrupted"
    );
    let empty_persisted = persisted
        .iter()
        .find(|s| s.id == empty_sid)
        .expect("empty_sid persisted");
    assert!(
        !empty_persisted.restart_interrupted,
        "seed={seed} step={step} ({reason}): persisted empty Starting session falsely flagged restart_interrupted"
    );

    // Status::Starting-only session (`last_seq == 1 && turn.is_none()`) is also NEVER falsely flagged.
    let status_only_info = hub.info(status_only_sid).unwrap();
    assert!(
        !status_only_info.restart_interrupted,
        "seed={seed} step={step} ({reason}): Status::Starting-only session falsely flagged restart_interrupted"
    );
    assert!(
        !hub.backlog(status_only_sid, 0)
            .unwrap()
            .iter()
            .any(|e| matches!(e.body, EventBody::Interrupted { .. })),
        "seed={seed} step={step} ({reason}): Status::Starting-only session must not emit Interrupted"
    );

    // Starting session WITH an open turn MUST be flagged interrupted and have its turn finalized.
    let open_turn_info = hub.info(open_turn_sid).unwrap();
    assert!(
        open_turn_info.restart_interrupted,
        "seed={seed} step={step} ({reason}): Starting session with open turn must be flagged restart_interrupted"
    );
    assert!(
        open_turn_info.turn.as_ref().is_some_and(|t| t.ended_at.is_some()),
        "seed={seed} step={step} ({reason}): Starting session open turn must be finalized on restore"
    );

    hub
}

#[tokio::test]
async fn chaos_hub_sequence_monotonicity_across_clear_rewind_and_restore() {
    let shared_tmp = tempfile::tempdir().unwrap();
    let accounts = Arc::new(crate::accounts::test_manager(
        shared_tmp.path().join("base"),
        shared_tmp.path().join("home"),
    ));
    let base_settings = chaos_settings();

    const SEEDS: u64 = 32;
    const STEPS: usize = 24;

    let mut total_restores = 0usize;
    let mut total_clears = 0usize;
    let mut total_rewinds = 0usize;

    for seed in 0..SEEDS {
        let mut rng = SplitMix64::new(0x22b2_0000_0000_0000u64 ^ seed);
        let seed_dir = tempfile::tempdir().unwrap();
        let db_path = seed_dir.path().join("seq-chaos.db");
        let cwd = seed_dir.path().display().to_string();

        let mut hub = Hub::with_accounts(
            Store::open(&db_path).unwrap(),
            base_settings.clone(),
            accounts.clone(),
        );
        test_hold_launches(&hub);

        let (agent_id, tool, _modes) = pick_structured_agent(&hub);
        let main_sid = format!("chaos-seq-{seed}");
        let empty_sid = format!("chaos-empty-start-{seed}");
        let status_only_sid = format!("chaos-stat-start-{seed}");
        let open_turn_sid = format!("chaos-open-start-{seed}");

        insert_seeded_session(
            &hub,
            mk_chaos_session(&main_sid, &agent_id, tool, &cwd, SessionStatus::Idle, None, 0),
        );

        let mut high_water_seq: i64 = 0;
        let mut user_seqs: Vec<i64> = Vec::new();

        for step in 0..STEPS {
            match rng.next_usize(10) {
                0 => {
                    // Emit UserMessage (opens turn & persists SessionInfo)
                    let commit = hub.emit_user_message(
                        &main_sid,
                        format!("user-{seed}-{step}"),
                        vec![],
                        None,
                        false,
                    );
                    assert!(
                        commit.seq > high_water_seq,
                        "seed={seed} step={step}: UserMessage seq {} <= high_water {}",
                        commit.seq,
                        high_water_seq
                    );
                    high_water_seq = commit.seq;
                    user_seqs.push(commit.seq);
                }
                1 => {
                    // Emit AssistantText
                    let seq = hub.emit_returning_seq(
                        &main_sid,
                        0,
                        EventBody::AssistantText {
                            id: format!("ast-{seed}-{step}"),
                            text: format!("assistant reply {step}"),
                        },
                    );
                    assert!(
                        seq > high_water_seq,
                        "seed={seed} step={step}: AssistantText seq {} <= high_water {}",
                        seq,
                        high_water_seq
                    );
                    high_water_seq = seq;
                }
                2 => {
                    // Emit ToolCall
                    let seq = hub.emit_returning_seq(
                        &main_sid,
                        0,
                        EventBody::ToolCall {
                            id: format!("tc-{seed}-{step}"),
                            name: "Edit".into(),
                            title: format!("src/mod_{step}.rs"),
                            input: json!({ "path": format!("src/mod_{step}.rs") }),
                            diffs: vec![FileDiff {
                                path: format!("src/mod_{step}.rs"),
                                old_text: None,
                                new_text: None,
                                unified: None,
                            }],
                        },
                    );
                    assert!(
                        seq > high_water_seq,
                        "seed={seed} step={step}: ToolCall seq {} <= high_water {}",
                        seq,
                        high_water_seq
                    );
                    high_water_seq = seq;
                }
                3 => {
                    // Emit TurnEnd
                    let seq = hub.emit_returning_seq(
                        &main_sid,
                        0,
                        EventBody::TurnEnd {
                            stop_reason: Some("end_turn".into()),
                            model: None,
                        },
                    );
                    assert!(
                        seq > high_water_seq,
                        "seed={seed} step={step}: TurnEnd seq {} <= high_water {}",
                        seq,
                        high_water_seq
                    );
                    high_water_seq = seq;
                }
                4 => {
                    // Populate dirty pending / background_tasks / open turn state
                    dirty_session_for_crash(&hub, &main_sid, &mut rng, step);
                }
                5 => {
                    // Full Hub::clear (delete_events + save_session + emit Cleared)
                    hub.clear(&main_sid).await.unwrap();
                    user_seqs.clear();
                    total_clears += 1;
                    let after = hub.info(&main_sid).unwrap();
                    assert!(
                        after.last_seq > high_water_seq,
                        "seed={seed} step={step}: clear last_seq {} did not advance past {}",
                        after.last_seq,
                        high_water_seq
                    );
                    high_water_seq = after.last_seq;
                }
                6 => {
                    // Simulated mid-/clear crash: save_session + delete_events, optionally emit Cleared, then crash & restore
                    let cur_info = hub.info(&main_sid).unwrap();
                    hub.store.save_session(&cur_info).unwrap();
                    hub.store.delete_events(&main_sid).unwrap();
                    user_seqs.clear();
                    total_clears += 1;
                    if rng.next_bool() {
                        let cleared_seq =
                            hub.emit_returning_seq(&main_sid, 0, EventBody::Cleared {});
                        assert!(cleared_seq > high_water_seq);
                        high_water_seq = cleared_seq;
                    }
                    hub = crash_and_verify_restore(
                        hub,
                        &db_path,
                        &base_settings,
                        &accounts,
                        &agent_id,
                        tool,
                        &cwd,
                        &main_sid,
                        &empty_sid,
                        &status_only_sid,
                        &open_turn_sid,
                        &mut high_water_seq,
                        seed,
                        step,
                        "mid_clear_crash",
                    );
                    total_restores += 1;
                }
                7 => {
                    // Truncate events (mid-rewind crash or truncate + emit Rewound)
                    let target_opt = (!user_seqs.is_empty())
                        .then(|| user_seqs[rng.next_usize(user_seqs.len())]);
                    if let Some(target_seq) = target_opt {
                        let cur_info = hub.info(&main_sid).unwrap();
                        if rng.next_bool() {
                            hub.store
                                .truncate_events_and_save_session(&main_sid, target_seq, &cur_info)
                                .unwrap();
                        } else {
                            hub.store.save_session(&cur_info).unwrap();
                            hub.store.truncate_events_from(&main_sid, target_seq).unwrap();
                        }
                        user_seqs.retain(|&s| s < target_seq);
                        total_rewinds += 1;
                        if rng.next_bool() {
                            let rw_seq = hub.emit_returning_seq(
                                &main_sid,
                                0,
                                EventBody::Rewound {
                                    to_seq: target_seq,
                                    turn: 1,
                                    files_restored: false,
                                    undo_ref: None,
                                },
                            );
                            assert!(
                                rw_seq > high_water_seq,
                                "seed={seed} step={step}: Rewound seq {} <= high_water {}",
                                rw_seq,
                                high_water_seq
                            );
                            high_water_seq = rw_seq;
                        } else {
                            hub = crash_and_verify_restore(
                                hub,
                                &db_path,
                                &base_settings,
                                &accounts,
                                &agent_id,
                                tool,
                                &cwd,
                                &main_sid,
                                &empty_sid,
                                &status_only_sid,
                                &open_turn_sid,
                                &mut high_water_seq,
                                seed,
                                step,
                                "mid_rewind_crash",
                            );
                            total_restores += 1;
                        }
                    } else {
                        let commit = hub.emit_user_message(
                            &main_sid,
                            format!("seed-user-{seed}-{step}"),
                            vec![],
                            None,
                            false,
                        );
                        assert!(commit.seq > high_water_seq);
                        high_water_seq = commit.seq;
                        user_seqs.push(commit.seq);
                    }
                }
                8 => {
                    // Real Hub::rewind(restore_files=false) when quiescent and a UserMessage exists
                    let cur = hub.info(&main_sid).unwrap();
                    let eligible = !matches!(
                        cur.status,
                        SessionStatus::Running
                            | SessionStatus::WaitingPermission
                            | SessionStatus::Starting
                    ) && cur.background_tasks.is_empty();
                    if eligible && !user_seqs.is_empty() {
                        let target_seq = user_seqs[rng.next_usize(user_seqs.len())];
                        hub.rewind(&main_sid, target_seq, false).unwrap();
                        user_seqs.retain(|&s| s < target_seq);
                        total_rewinds += 1;
                        let after = hub.info(&main_sid).unwrap();
                        assert!(
                            after.last_seq > high_water_seq,
                            "seed={seed} step={step}: Hub::rewind last_seq {} <= high_water {}",
                            after.last_seq,
                            high_water_seq
                        );
                        high_water_seq = after.last_seq;
                    } else {
                        dirty_session_for_crash(&hub, &main_sid, &mut rng, step);
                    }
                }
                _ => {
                    // Simulated mid-turn crash + Hub::restore()
                    dirty_session_for_crash(&hub, &main_sid, &mut rng, step);
                    hub = crash_and_verify_restore(
                        hub,
                        &db_path,
                        &base_settings,
                        &accounts,
                        &agent_id,
                        tool,
                        &cwd,
                        &main_sid,
                        &empty_sid,
                        &status_only_sid,
                        &open_turn_sid,
                        &mut high_water_seq,
                        seed,
                        step,
                        "mid_turn_crash",
                    );
                    total_restores += 1;
                }
            }
        }

        // Guaranteed final dirty crash & restore check at the end of every seed.
        dirty_session_for_crash(&hub, &main_sid, &mut rng, STEPS);
        hub = crash_and_verify_restore(
            hub,
            &db_path,
            &base_settings,
            &accounts,
            &agent_id,
            tool,
            &cwd,
            &main_sid,
            &empty_sid,
            &status_only_sid,
            &open_turn_sid,
            &mut high_water_seq,
            seed,
            STEPS,
            "final_seed_restore",
        );
        total_restores += 1;

        // Release SQLite handles explicitly before dropping `seed_dir` (required on Windows).
        hub.store.close_readers();
        drop(hub);
        drop(seed_dir);
    }

    assert!(
        total_restores >= SEEDS as usize,
        "must execute at least one restore per seed"
    );
    assert!(total_clears > 0, "chaos suite must exercise /clear paths");
    assert!(total_rewinds > 0, "chaos suite must exercise rewind paths");
}
