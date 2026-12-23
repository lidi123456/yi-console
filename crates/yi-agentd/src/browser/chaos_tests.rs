//! Deterministic multi-seed chaos tests (64 seeds each, zero Chrome launch) for `yi_browser`:
//! 1. SEC-05 profile & cookie isolation, ephemeral vs persistent boundaries, Copilot borrow/release,
//!    `plan`-mode enforcement, profile creation/deletion, and clean teardown.
//! 2. Domain allowlist & WHATWG backslash / authority / redirect / IPv6 URL confusion checks
//!    (`extract_url_host`, `yi_browser::net::domain_allowed`, `cookie_matches_delete`, `clean_domains`).
//! 3. Session grant lifecycle, ticket fencing on re-configure, `active_profile_counts` bijection,
//!    legacy persistent-profile exclusivity, and `ProfileHost::can_reap_idle` invariants.

use super::*;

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

    fn next_bool(&mut self) -> bool {
        (self.next_u64() & 1) == 1
    }
}

fn ensure_isolated_home() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        if std::env::var_os("YI_CONSOLE_HOME").is_none() {
            std::env::set_var(
                "YI_CONSOLE_HOME",
                std::env::temp_dir().join(format!("yi-browser-test-{}", std::process::id())),
            );
        }
    });
}

fn stub_browser_settings(dir: &Path) -> DaemonSettings {
    ensure_isolated_home();
    let exe = dir.join(if cfg!(windows) { "chrome.exe" } else { "chrome" });
    if !exe.exists() {
        std::fs::write(&exe, b"").unwrap();
    }
    let mut s = DaemonSettings::default();
    s.browser.executable_path = Some(exe.to_string_lossy().into_owned());
    s
}

fn mcp_call(action: &str, args: Value) -> Value {
    json!({
        "method": "tools/call",
        "params": {
            "name": "browser_call",
            "arguments": { "action": action, "args": args }
        }
    })
}

fn mcp_profile(args: Value) -> Value {
    mcp_call("profile", args)
}

fn is_mcp_tool_error(resp: &Value) -> bool {
    resp.get("isError").and_then(Value::as_bool) == Some(true)
}

fn mk_cookie(name: &str, value: &str, domain: &str, partition_site: Option<&str>) -> BrowserCookie {
    BrowserCookie {
        name: name.to_string(),
        value: value.to_string(),
        domain: domain.to_string(),
        path: "/".to_string(),
        expires: None,
        http_only: true,
        secure: true,
        same_site: Some("Lax".to_string()),
        partition_key: partition_site.map(|s| json!({ "topLevelSite": s })),
    }
}

#[derive(Clone)]
struct ShadowSession {
    sid: String,
    enabled: bool,
    paused: bool,
    plan_mode: bool,
    shared: bool,
    persistent_access: bool,
    allowed_profiles: HashSet<String>,
    active_profile: Option<String>,
    ticket: String,
}

impl ShadowSession {
    fn can_use_profile(&self, pid: &str) -> bool {
        self.persistent_access || self.allowed_profiles.contains(pid)
    }
}

fn read_cookie_seed(profile_id: &str) -> Vec<BrowserCookie> {
    let p = container_dir(profile_id).join(COOKIE_SEED_FILE);
    std::fs::read(p)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Vec<BrowserCookie>>(&bytes).ok())
        .unwrap_or_default()
}

#[tokio::test]
async fn chaos_profile_isolation_grants_copilot_and_plan_mode() {
    let tmp = tempfile::tempdir().unwrap();
    let settings = stub_browser_settings(tmp.path());
    let accounts = Arc::new(crate::accounts::test_manager(
        tmp.path().join("acct-base"),
        tmp.path().join("acct-home"),
    ));
    let (template_hub, _em, _rx) = crate::hub::test_emitter();
    let base_info = template_hub.info("s").unwrap();
    let run_tag = uuid::Uuid::new_v4().simple().to_string()[..8].to_string();

    for seed in 0u64..64 {
        let mut rng = SplitMix64::new(0xB405_E400_0000_0000 ^ seed);
        let hub = crate::hub::Hub::with_accounts(
            crate::store::Store::open_memory().unwrap(),
            settings.clone(),
            accounts.clone(),
        );

        // Create two pre-existing persistent profiles with distinct offline cookie seeds BEFORE any AI session starts.
        let vault_name = format!("CorpVault-{seed}");
        let work_name = format!("WorkSSO-{seed}");
        let vault_pid = hub
            .create_browser_profile(&json!({"name": vault_name, "color": "red"}))
            .unwrap()
            .profile
            .id;
        let work_pid = hub
            .create_browser_profile(&json!({"name": work_name, "color": "blue"}))
            .unwrap()
            .profile
            .id;

        let vault_secret = format!("secret-vault-{seed}");
        let work_secret = format!("secret-work-{seed}");
        hub.browsers
            .profile_cookies(
                &vault_pid,
                &json!({
                    "action": "import",
                    "cookies": [mk_cookie("vault_tok", &vault_secret, "vault.corp.test", None)]
                }),
                &settings,
            )
            .await
            .unwrap();
        hub.browsers
            .profile_cookies(
                &work_pid,
                &json!({
                    "action": "import",
                    "cookies": [
                        mk_cookie("work_tok", &work_secret, "work.corp.test", None),
                        mk_cookie("chips_tok", &work_secret, "work.corp.test", Some("https://parent.test")),
                    ]
                }),
                &settings,
            )
            .await
            .unwrap();

        let eph_sid = format!("ch-eph-{seed}-{run_tag}");
        let bound_sid = format!("ch-bnd-{seed}-{run_tag}");
        let parent_sid = format!("ch-par-{seed}-{run_tag}");
        let copilot_sid = format!("ch-cop-{seed}-{run_tag}");
        let panel_sid = format!("fpweb-ch{seed}-{run_tag}");

        let mut _mock_rxs = Vec::new();
        for (sid, side_chat) in [
            (&eph_sid, false),
            (&bound_sid, false),
            (&copilot_sid, true),
        ] {
            let mut info = base_info.clone();
            info.id = sid.clone();
            info.side_chat = side_chat;
            info.permission_mode = Some("default".into());
            info.browser_profile_id = None;
            if side_chat {
                info.parent_id = Some(parent_sid.clone());
            }
            if let Some(rx) = hub.test_insert_session(info) {
                _mock_rxs.push(rx);
            }
        }

        hub.browsers.configure_with_profile(&eph_sid, None, &settings).unwrap();
        hub.browsers.configure_with_profile(&bound_sid, Some(&work_pid), &settings).unwrap();
        hub.set_session_browser_profile(&bound_sid, Some(work_pid.clone()));
        hub.browsers.configure_container(&parent_sid, &work_pid, &settings).unwrap();
        hub.browsers.configure_shared(&copilot_sid, &parent_sid, &settings).unwrap();
        hub.browsers.configure_panel_view(&panel_sid, &work_pid, &settings).unwrap();

        let get_ticket = |sid: &str| -> String {
            hub.browsers.grants.lock().unwrap()[sid].ticket.clone()
        };

        let mut sessions = vec![
            ShadowSession {
                sid: eph_sid.clone(),
                enabled: true,
                paused: false,
                plan_mode: false,
                shared: false,
                persistent_access: false,
                allowed_profiles: HashSet::new(),
                active_profile: None,
                ticket: get_ticket(&eph_sid),
            },
            ShadowSession {
                sid: bound_sid.clone(),
                enabled: true,
                paused: false,
                plan_mode: false,
                shared: false,
                persistent_access: true,
                allowed_profiles: HashSet::from([work_pid.clone()]),
                active_profile: Some(work_pid.clone()),
                ticket: get_ticket(&bound_sid),
            },
            ShadowSession {
                sid: copilot_sid.clone(),
                enabled: true,
                paused: false,
                plan_mode: false,
                shared: true,
                persistent_access: false,
                allowed_profiles: HashSet::from([work_pid.clone()]),
                active_profile: Some(work_pid.clone()),
                ticket: get_ticket(&copilot_sid),
            },
        ];
        let mut parent_enabled = true;
        let mut parent_paused = false;
        let mut known_profiles: Vec<String> = vec![vault_pid.clone(), work_pid.clone()];

        for step in 0..20 {
            let ctx = format!("browser-chaos seed={seed} step={step}");
            match rng.next_usize(10) {
                // 0: Adversarial MCP profile switch / pivot attempt (SEC-05 invariant)
                0 | 1 => {
                    let sidx = rng.next_usize(sessions.len());
                    let target_choice = rng.next_usize(known_profiles.len() + 1);
                    let target_pid = if target_choice == known_profiles.len() {
                        None
                    } else {
                        Some(known_profiles[target_choice].clone())
                    };
                    let action_alias = ["use", "switch", "select"][rng.next_usize(3)];
                    let req = mcp_profile(json!({
                        "action": action_alias,
                        "profile": target_pid.as_deref().unwrap_or("ephemeral"),
                    }));

                    let s = &mut sessions[sidx];
                    let before_pid = hub.browsers.session_profile_id(&s.sid);
                    let res = hub.browsers.mcp(&hub, &s.sid, &s.ticket, req).await;

                    if !s.enabled {
                        assert!(res.is_err(), "{ctx}: disabled session must fail grant check");
                    } else if s.plan_mode {
                        let resp = res.unwrap_or_else(|e| panic!("{ctx}: unexpected MCP err in plan mode: {e:#}"));
                        assert!(
                            is_mcp_tool_error(&resp),
                            "{ctx}: plan mode must refuse profile switch: {resp}"
                        );
                        assert_eq!(hub.browsers.session_profile_id(&s.sid), before_pid);
                    } else if s.paused {
                        assert!(res.is_err(), "{ctx}: paused session must fail active grant check");
                    } else {
                        let resp = res.unwrap_or_else(|e| panic!("{ctx}: unexpected MCP err: {e:#}"));
                        let should_succeed = !s.shared
                            && target_pid
                                .as_deref()
                                .is_none_or(|pid| s.can_use_profile(pid));
                        if should_succeed {
                            assert!(
                                !is_mcp_tool_error(&resp),
                                "{ctx}: authorized switch to {target_pid:?} failed: {resp}"
                            );
                            s.active_profile = target_pid.clone();
                            assert_eq!(hub.browsers.session_profile_id(&s.sid), target_pid);
                            assert_eq!(hub.info(&s.sid).unwrap().browser_profile_id, target_pid);
                        } else {
                            assert!(
                                is_mcp_tool_error(&resp),
                                "{ctx}: SEC-05 violation — unauthorized switch succeeded (shared={} persistent={} target={target_pid:?}): {resp}",
                                s.shared, s.persistent_access
                            );
                            assert_eq!(
                                hub.browsers.session_profile_id(&s.sid),
                                before_pid,
                                "{ctx}: failed switch mutated active profile"
                            );
                        }
                    }
                }

                // 2: Adversarial MCP clone attempt from pre-existing `vault_pid`
                2 => {
                    let sidx = rng.next_usize(sessions.len());
                    let s = &mut sessions[sidx];
                    let before_count = hub.store.list_browser_profiles().unwrap().len();
                    let req = mcp_profile(json!({
                        "action": "create",
                        "name": format!("Clone-{seed}-{step}"),
                        "cloneFrom": vault_pid,
                    }));
                    let res = hub.browsers.mcp(&hub, &s.sid, &s.ticket, req).await;
                    if !s.enabled {
                        assert!(res.is_err(), "{ctx}: disabled clone must fail");
                        assert_eq!(hub.store.list_browser_profiles().unwrap().len(), before_count);
                    } else if s.plan_mode {
                        let resp = res.unwrap();
                        assert!(is_mcp_tool_error(&resp), "{ctx}: plan mode must refuse clone");
                        assert_eq!(hub.store.list_browser_profiles().unwrap().len(), before_count);
                    } else if s.paused {
                        assert!(res.is_err(), "{ctx}: paused clone must fail");
                        assert_eq!(hub.store.list_browser_profiles().unwrap().len(), before_count);
                    } else {
                        let resp = res.unwrap();
                        let allowed = !s.shared && s.can_use_profile(&vault_pid);
                        if !allowed {
                            assert!(
                                is_mcp_tool_error(&resp),
                                "{ctx}: SEC-05 violation — unauthorized clone of vault_pid succeeded: {resp}"
                            );
                            assert_eq!(
                                hub.store.list_browser_profiles().unwrap().len(),
                                before_count,
                                "{ctx}: rejected clone must not create a profile"
                            );
                        } else {
                            assert!(!is_mcp_tool_error(&resp), "{ctx}: authorized clone failed: {resp}");
                            if let Some(new_pid) = hub.browsers.session_profile_id(&s.sid) {
                                if !known_profiles.contains(&new_pid) {
                                    known_profiles.push(new_pid.clone());
                                }
                                s.allowed_profiles.insert(new_pid.clone());
                                s.active_profile = Some(new_pid);
                            }
                        }
                    }
                }

                // 3: Fresh MCP profile creation (no cloneFrom) on non-shared session -> must stay isolated from vault cookies
                3 => {
                    let sidx = rng.next_usize(2); // eph_sid or bound_sid
                    let use_now = rng.next_bool();
                    let req = mcp_profile(json!({
                        "action": "create",
                        "name": format!("Fresh-{seed}-{step}"),
                        "color": "green",
                        "use": use_now,
                    }));
                    let s = &mut sessions[sidx];
                    let res = hub.browsers.mcp(&hub, &s.sid, &s.ticket, req).await;
                    if !s.enabled {
                        assert!(res.is_err(), "{ctx}: disabled create must fail");
                    } else if s.plan_mode {
                        assert!(is_mcp_tool_error(&res.unwrap()), "{ctx}: plan mode must refuse create");
                    } else if s.paused {
                        assert!(res.is_err(), "{ctx}: paused create must fail");
                    } else {
                        let resp = res.unwrap();
                        assert!(!is_mcp_tool_error(&resp), "{ctx}: fresh create failed: {resp}");
                        let all_now = hub.store.list_browser_profiles().unwrap();
                        let created = all_now
                            .iter()
                            .find(|p| !known_profiles.contains(&p.id))
                            .expect("freshly created profile must be in store");
                        // Fresh profile MUST have zero leaked cookies from vault_pid or work_pid.
                        assert!(
                            read_cookie_seed(&created.id).is_empty(),
                            "{ctx}: fresh profile leaked cookies from another container"
                        );
                        let new_pid = created.id.clone();
                        known_profiles.push(new_pid.clone());
                        s.allowed_profiles.insert(new_pid.clone());
                        if use_now {
                            s.active_profile = Some(new_pid.clone());
                            assert_eq!(hub.browsers.session_profile_id(&s.sid).as_deref(), Some(new_pid.as_str()));
                        }
                    }
                }

                // 4: Plan-mode toggle + verify read-only gating on cookies/storage/click vs profile list
                4 => {
                    let sidx = rng.next_usize(sessions.len());
                    let next_plan = !sessions[sidx].plan_mode;
                    sessions[sidx].plan_mode = next_plan;
                    crate::hub::test_set_permission_mode(
                        &hub,
                        &sessions[sidx].sid,
                        if next_plan { "plan" } else { "default" },
                    );
                    let s = &sessions[sidx];
                    if s.enabled && !s.paused && s.plan_mode {
                        let list_r = hub.browsers.mcp(&hub, &s.sid, &s.ticket, mcp_profile(json!({"action": "list"}))).await.unwrap();
                        assert!(!is_mcp_tool_error(&list_r), "{ctx}: plan mode must allow profile list");
                        for (act, a) in [
                            ("browser_cookies", json!({"action": "get", "all": true})),
                            ("browser_storage", json!({"action": "get"})),
                            ("browser_click", json!({"ref": "e1"})),
                        ] {
                            let blocked = hub.browsers.mcp(&hub, &s.sid, &s.ticket, mcp_call(act, a)).await.unwrap();
                            assert!(is_mcp_tool_error(&blocked), "{ctx}: plan mode must block {act}");
                        }
                    }
                }

                // 5: Forbidden MCP delete must NEVER remove any profile
                5 => {
                    let sidx = rng.next_usize(sessions.len());
                    let s = &sessions[sidx];
                    let before_count = hub.store.list_browser_profiles().unwrap().len();
                    let del_act = if rng.next_bool() { "delete" } else { "remove" };
                    let req = mcp_profile(json!({"action": del_act, "profile": vault_pid}));
                    let res = hub.browsers.mcp(&hub, &s.sid, &s.ticket, req).await;
                    if !s.enabled {
                        assert!(res.is_err());
                    } else if s.plan_mode {
                        assert!(is_mcp_tool_error(&res.unwrap()), "{ctx}: plan mode must refuse delete");
                    } else if s.paused {
                        assert!(res.is_err());
                    } else {
                        assert!(is_mcp_tool_error(&res.unwrap()), "{ctx}: MCP profile delete must always fail");
                    }
                    assert_eq!(hub.store.list_browser_profiles().unwrap().len(), before_count);
                }

                // 6: User/RPC `switch_profile` between persistent and ephemeral (revocation of persistent_access)
                6 => {
                    let sidx = rng.next_usize(2); // eph_sid or bound_sid
                    let s = &mut sessions[sidx];
                    if s.enabled {
                        let to_persistent = rng.next_bool();
                        let next_pid = to_persistent.then(|| work_pid.clone());
                        hub.browsers
                            .switch_profile(&s.sid, next_pid.as_deref(), None, &settings)
                            .await
                            .unwrap();
                        hub.set_session_browser_profile(&s.sid, next_pid.clone());
                        s.active_profile = next_pid.clone();
                        if let Some(pid) = next_pid {
                            s.persistent_access = true;
                            s.allowed_profiles.insert(pid);
                        } else {
                            s.persistent_access = false;
                            s.allowed_profiles.clear();
                        }
                    }
                }

                // 7: Pause / resume interleaving on owner, copilot, and AI sessions
                7 => {
                    let choice = rng.next_usize(3);
                    if choice == 0 && parent_enabled {
                        parent_paused = !parent_paused;
                        let act = if parent_paused { "pause" } else { "resume" };
                        hub.browsers.change(&parent_sid, act).unwrap();
                        if sessions[2].enabled {
                            sessions[2].paused = parent_paused;
                        }
                    } else if choice == 1 && sessions[2].enabled {
                        sessions[2].paused = !sessions[2].paused;
                        let act = if sessions[2].paused { "pause" } else { "resume" };
                        hub.browsers.change(&copilot_sid, act).unwrap();
                    } else if sessions[0].enabled {
                        sessions[0].paused = !sessions[0].paused;
                        let act = if sessions[0].paused { "pause" } else { "resume" };
                        hub.browsers.change(&eph_sid, act).unwrap();
                    }
                    for s in &sessions {
                        assert_eq!(
                            hub.browsers.authorizes(&s.sid, "mcp__yi_browser__browser_call"),
                            s.enabled && !s.paused,
                            "{ctx}: authorizes mismatch for {}",
                            s.sid
                        );
                    }
                }

                // 8: Copilot borrow / release / re-borrow + parent container close/re-open
                8 => {
                    if sessions[2].enabled && rng.next_bool() {
                        // Stopping copilot must release only copilot, leaving parent_sid intact.
                        hub.browsers.change(&copilot_sid, "stop").unwrap();
                        sessions[2].enabled = false;
                        sessions[2].paused = false;
                        assert!(!hub.browsers.enabled(&copilot_sid));
                        assert!(!ticket_path(&copilot_sid).exists());
                        assert_eq!(hub.browsers.enabled(&parent_sid), parent_enabled);
                    } else if parent_enabled && !sessions[2].enabled {
                        hub.browsers.configure_shared(&copilot_sid, &parent_sid, &settings).unwrap();
                        sessions[2].enabled = true;
                        sessions[2].paused = false;
                        sessions[2].persistent_access = false;
                        sessions[2].allowed_profiles = HashSet::from([work_pid.clone()]);
                        sessions[2].active_profile = Some(work_pid.clone());
                        sessions[2].ticket = get_ticket(&copilot_sid);
                        let g = hub.browsers.grants.lock().unwrap();
                        assert!(Arc::ptr_eq(&g[&parent_sid].slot, &g[&copilot_sid].slot));
                        // Shared Copilot upload roots must never include user home.
                        let dl = g[&copilot_sid].slot.downloads_dir();
                        let roots = Browsers::upload_roots_for_grant(true, "~", &copilot_sid, &dl);
                        assert!(!roots.roots.contains(&crate::paths::expand("~")));
                    } else if parent_enabled {
                        // Closing parent container tears down BOTH parent and copilot cleanly.
                        hub.browsers.close_container_slot(&parent_sid).await;
                        parent_enabled = false;
                        parent_paused = false;
                        sessions[2].enabled = false;
                        sessions[2].paused = false;
                        assert!(!hub.browsers.enabled(&parent_sid));
                        assert!(!hub.browsers.enabled(&copilot_sid));
                        assert!(!ticket_path(&parent_sid).exists());
                        assert!(!ticket_path(&copilot_sid).exists());
                    } else {
                        // Re-open parent container + re-borrow copilot.
                        hub.browsers.configure_container(&parent_sid, &work_pid, &settings).unwrap();
                        parent_enabled = true;
                        parent_paused = false;
                        hub.browsers.configure_shared(&copilot_sid, &parent_sid, &settings).unwrap();
                        sessions[2].enabled = true;
                        sessions[2].paused = false;
                        sessions[2].ticket = get_ticket(&copilot_sid);
                    }
                }

                // 9: Cross-profile cookie mutations & temporary profile creation/deletion
                _ => {
                    // Mutate & clear cookies on `work_pid`; `vault_pid` cookie seed must stay 100% untouched.
                    hub.browsers
                        .profile_cookies(
                            &work_pid,
                            &json!({
                                "action": "delete",
                                "name": "work_tok",
                                "domain": "work.corp.test",
                                "path": "/"
                            }),
                            &settings,
                        )
                        .await
                        .unwrap();
                    hub.browsers
                        .session_clear_data("", &work_pid, true, true)
                        .await
                        .unwrap();
                    assert!(read_cookie_seed(&work_pid).is_empty());
                    let vault_cookies = read_cookie_seed(&vault_pid);
                    assert_eq!(
                        vault_cookies.len(),
                        1,
                        "{ctx}: clearing work_pid affected vault_pid cookies"
                    );
                    assert_eq!(vault_cookies[0].value, vault_secret);

                    // Create a temporary profile, bind a throwaway panel view to it, verify non-force delete fails, then force delete succeeds.
                    let temp_pid = hub
                        .create_browser_profile(&json!({"name": format!("Temp-{seed}-{step}")}))
                        .unwrap()
                        .profile
                        .id;
                    let temp_panel = format!("fpweb-tmp{seed}s{step}-{run_tag}");
                    hub.browsers.configure_panel_view(&temp_panel, &temp_pid, &settings).unwrap();
                    assert!(
                        hub.delete_browser_profile(&temp_pid, false).await.is_err(),
                        "{ctx}: non-force delete of in-use profile must fail"
                    );
                    hub.delete_browser_profile(&temp_pid, true).await.unwrap();
                    assert!(!hub.browsers.enabled(&temp_panel));
                    assert!(!container_dir(&temp_pid).exists());
                }
            }

            // Per-step bijection invariant: live `session_profile_id` matches shadow `active_profile`.
            for s in &sessions {
                let expected = s.enabled.then(|| s.active_profile.clone()).flatten();
                assert_eq!(
                    hub.browsers.session_profile_id(&s.sid),
                    expected,
                    "{ctx}: active_profile diverged for {}",
                    s.sid
                );
            }
        }

        // Verify zero real Chrome processes were ever launched.
        assert_eq!(hub.browsers.status(None, &settings)["runningBrowsers"], 0);

        // Clean teardown of all sessions and profiles for this seed.
        hub.browsers.change(&eph_sid, "stop").unwrap();
        hub.browsers.change(&bound_sid, "stop").unwrap();
        hub.browsers.close_container_slot(&parent_sid).await;
        hub.browsers.close_container_slot(&panel_sid).await;
        for prof in hub.store.list_browser_profiles().unwrap() {
            hub.browsers.close_profile_slots(&prof.id).await;
            remove_container_dir(&prof.id);
        }

        assert!(
            hub.browsers.grants.lock().unwrap().is_empty(),
            "seed={seed}: leftover browser grants after teardown"
        );
        assert!(
            hub.browsers.active_profile_counts(&HashSet::new()).is_empty(),
            "seed={seed}: leftover active_profile_counts after teardown"
        );
        for sid in [&eph_sid, &bound_sid, &parent_sid, &copilot_sid] {
            assert!(
                !ticket_path(sid).exists(),
                "seed={seed}: leftover ticket file for {sid}"
            );
        }
    }
}

#[test]
fn chaos_domain_allowlist_and_url_host_whatwg_confusion() {
    let exact_pool = [
        "app.example.com",
        "api.internal.test",
        "portal.acme.org",
        "127.0.0.1",
    ];
    let wild_pool = [
        "*.corp.dev",
        "*.svc.local",
        "*.bank.example",
    ];
    let evil_pool = [
        "evil.tld",
        "attacker.example",
        "phish.invalid",
        "198.51.100.7",
    ];
    let schemes = ["http", "https", "ws", "wss"];

    for seed in 0u64..64 {
        let mut rng = SplitMix64::new(0xD0A1_A110_0000_0000 ^ seed);
        let exact = exact_pool[rng.next_usize(exact_pool.len())];
        let wild = wild_pool[rng.next_usize(wild_pool.len())];
        let wild_base = wild.strip_prefix("*.").unwrap();
        let evil = evil_pool[rng.next_usize(evil_pool.len())];

        // Normalize dirty host-setting inputs through `clean_domains`.
        let raw_allowed = vec![
            format!("  https://{}/ ", exact.to_ascii_uppercase()),
            String::new(),
            format!(" {wild} "),
        ];
        let allowed = clean_domains(&raw_allowed);
        assert_eq!(allowed, vec![exact.to_string(), wild.to_string()]);

        let sub_cookie = mk_cookie("sid", "v", exact, None);
        let parent_cookie = mk_cookie("psid", "v", &format!(".{wild_base}"), None);
        let chips_cookie = mk_cookie("sid", "v", exact, Some(&format!("https://{exact}")));

        for step in 0..40 {
            let ctx = format!("domain-chaos seed={seed} step={step}");
            let scheme = schemes[rng.next_usize(schemes.len())];
            let http_scheme = if rng.next_bool() { "https" } else { "http" };
            let sub = format!("s{}.n{}", rng.next_u64() % 17, rng.next_u64() % 13);
            let port = 1000 + (rng.next_u64() % 50000);

            // Legitimate exact, wildcard-base, wildcard-subdomain, trailing-dot, and WHATWG backslash path URLs.
            let ok_exact = format!("{scheme}://{exact}:{port}/ok?x=1#h");
            assert!(yi_browser::net::domain_allowed(&allowed, &ok_exact), "{ctx}: {ok_exact}");
            let ok_wild = format!("{scheme}://{sub}.{wild_base}/path");
            assert!(yi_browser::net::domain_allowed(&allowed, &ok_wild), "{ctx}: {ok_wild}");
            let ok_wild_base = format!("{scheme}://{wild_base}/");
            assert!(yi_browser::net::domain_allowed(&allowed, &ok_wild_base), "{ctx}: {ok_wild_base}");
            let ok_bs_path = format!("{http_scheme}://{exact}\\nested\\path");
            assert!(yi_browser::net::domain_allowed(&allowed, &ok_bs_path), "{ctx}: {ok_bs_path}");
            assert_eq!(extract_url_host(&ok_bs_path), Some(exact), "{ctx}: {ok_bs_path}");

            // WHATWG backslash authority / userinfo / redirect / query / fragment smuggling MUST resolve to `evil` and be denied.
            let evil_cases = [
                format!("{http_scheme}://{evil}\\@{exact}/"),
                format!("{http_scheme}://user@{evil}\\@{exact}/login"),
                format!("{http_scheme}://{evil}\\{exact}/"),
                format!("{http_scheme}://{exact}@{evil}/"),
                format!("{http_scheme}://{exact}:443@{evil}/"),
                format!("{http_scheme}://user:pass@{evil}\\?@{exact}"),
                format!("{http_scheme}://{evil}?@{exact}"),
                format!("{http_scheme}://{evil}#@{exact}"),
                format!("{http_scheme}://{evil}\\@{sub}.{wild_base}/"),
                format!("{http_scheme}://{sub}.{wild_base}@{evil}/"),
            ];
            for bad in &evil_cases {
                assert_eq!(
                    extract_url_host(bad),
                    Some(evil),
                    "{ctx}: extract_url_host misparsed {bad}"
                );
                assert!(
                    !yi_browser::net::domain_allowed(&allowed, bad),
                    "{ctx}: domain_allowed accepted spoofed URL {bad}"
                );
                assert!(
                    !cookie_matches_delete(&sub_cookie, "sid", None, Some("/"), Some(bad), None),
                    "{ctx}: cookie_matches_delete matched spoofed URL {bad}"
                );
                assert!(
                    !cookie_matches_delete(&parent_cookie, "psid", None, Some("/"), Some(bad), None),
                    "{ctx}: parent cookie_matches_delete matched spoofed URL {bad}"
                );
            }

            // Suffix / prefix / subdomain-of-exact spoofs MUST be rejected.
            let spoof_hosts = [
                format!("{exact}.{evil}"),
                format!("not{wild_base}"),
                format!("evil-{exact}"),
                format!("sub.{exact}"),
            ];
            for sh in &spoof_hosts {
                let u = format!("{http_scheme}://{sh}/");
                assert!(
                    !yi_browser::net::domain_allowed(&allowed, &u),
                    "{ctx}: domain_allowed accepted spoof host {u}"
                );
                assert!(
                    !cookie_domain_matches_host(&format!(".{wild_base}"), sh),
                    "{ctx}: cookie_domain_matches_host matched {sh}"
                );
            }

            // IPv6 bracketed authority + backslash confusion.
            let ipv6_evil = format!("{http_scheme}://[::1]\\@{exact}/");
            assert_eq!(extract_url_host(&ipv6_evil), Some("::1"), "{ctx}: {ipv6_evil}");
            assert!(!yi_browser::net::domain_allowed(&allowed, &ipv6_evil), "{ctx}: {ipv6_evil}");
            assert!(yi_browser::net::domain_allowed(&["::1".into()], &format!("{http_scheme}://[::1]:{port}/ok")));

            // CHIPS partitionKey isolation on URL-based delete.
            let legit_url = format!("{http_scheme}://{exact}/app");
            assert!(cookie_matches_delete(&sub_cookie, "sid", None, Some("/"), Some(&legit_url), None));
            assert!(!cookie_matches_delete(&chips_cookie, "sid", None, Some("/"), Some(&legit_url), None));
            assert!(cookie_matches_delete(
                &chips_cookie,
                "sid",
                None,
                Some("/"),
                Some(&legit_url),
                chips_cookie.partition_key.as_ref()
            ));
        }
    }
}

#[tokio::test]
async fn chaos_session_grant_lifecycle_and_ticket_fencing() {
    let tmp = tempfile::tempdir().unwrap();
    let base_settings = stub_browser_settings(tmp.path());
    let run_tag = uuid::Uuid::new_v4().simple().to_string()[..8].to_string();

    for seed in 0u64..64 {
        let mut rng = SplitMix64::new(0x64A1_7F00_0000_0000 ^ seed);
        let b = Browsers::new();
        let pid_a = format!("bp-ca-{seed}-{run_tag}");
        let pid_b = format!("bp-cb-{seed}-{run_tag}");
        let ai_sids: Vec<String> = (0..3).map(|i| format!("ch-ai-{seed}-{i}-{run_tag}")).collect();
        let panel_sid = format!("fpweb-cl{seed}-{run_tag}");
        let bs_sid = format!("ch-bs-{seed}-{run_tag}");
        let copilot_sid = format!("ch-cp-{seed}-{run_tag}");

        // Shadow ground-truth map of non-shared active grants: sid -> Option<profile_id>.
        let mut non_shared: HashMap<String, Option<String>> = HashMap::new();
        let mut stale_tickets: HashMap<String, Vec<String>> = HashMap::new();
        let mut nonces_seen: HashSet<String> = HashSet::new();

        for step in 0..24 {
            let ctx = format!("grant-chaos seed={seed} step={step}");
            match rng.next_usize(7) {
                // Reconfigure an AI session (rotates ticket & nonce; old ticket must fail `check`).
                0 | 1 => {
                    let sid = &ai_sids[rng.next_usize(ai_sids.len())];
                    if let Some(old_t) = b.grants.lock().unwrap().get(sid).map(|g| g.ticket.clone()) {
                        stale_tickets.entry(sid.clone()).or_default().push(old_t);
                    }
                    let target = match rng.next_usize(3) {
                        0 => None,
                        1 => Some(pid_a.as_str()),
                        _ => Some(pid_b.as_str()),
                    };
                    b.configure_with_profile(sid, target, &base_settings).unwrap();
                    non_shared.insert(sid.clone(), target.map(String::from));

                    let (ticket, nonce) = {
                        let g = b.grants.lock().unwrap();
                        (g[sid].ticket.clone(), g[sid].nonce.clone())
                    };
                    assert!(nonces_seen.insert(nonce), "{ctx}: duplicate boundary nonce generated");
                    assert!(b.check(sid, &ticket, true).is_ok());
                    if let Some(olds) = stale_tickets.get(sid) {
                        for old in olds {
                            assert!(
                                b.check(sid, old, false).is_err(),
                                "{ctx}: stale ticket remained valid after reconfigure"
                            );
                        }
                    }
                }

                // Configure / switch / close panel view `fpweb-*`.
                2 => {
                    if non_shared.contains_key(&panel_sid) && rng.next_bool() {
                        b.close_container_slot(&panel_sid).await;
                        non_shared.remove(&panel_sid);
                    } else {
                        let pid = if rng.next_bool() { &pid_a } else { &pid_b };
                        b.configure_panel_view(&panel_sid, pid, &base_settings).unwrap();
                        non_shared.insert(panel_sid.clone(), Some(pid.clone()));
                    }
                }

                // Configure standalone BrowserSession + optional Copilot + idle-reap check.
                3 => {
                    if !non_shared.contains_key(&bs_sid) {
                        let pid = if rng.next_bool() { &pid_a } else { &pid_b };
                        b.configure_container(&bs_sid, pid, &base_settings).unwrap();
                        non_shared.insert(bs_sid.clone(), Some(pid.clone()));
                        if rng.next_bool() {
                            b.configure_shared(&copilot_sid, &bs_sid, &base_settings).unwrap();
                        }
                        // Resident BrowserSession slot registered on ProfileHost must block idle reaping.
                        let (host, slot) = {
                            let g = b.grants.lock().unwrap();
                            let s = g[&bs_sid].slot.clone();
                            let h = s.profile_host().unwrap();
                            (h, s)
                        };
                        host.register_slot(&slot);
                        let stale = Instant::now()
                            .checked_sub(Duration::from_millis(50))
                            .unwrap_or_else(Instant::now);
                        *host.last_used.lock().unwrap() = Some(stale);
                        assert!(
                            !host.can_reap_idle(true, Duration::from_millis(10)),
                            "{ctx}: resident BrowserSession must block idle reap"
                        );
                        assert!(
                            !host.can_reap_idle(false, Duration::from_millis(10)),
                            "{ctx}: headed host must never idle reap"
                        );
                    } else {
                        b.close_container_slot(&bs_sid).await;
                        non_shared.remove(&bs_sid);
                        assert!(!b.enabled(&copilot_sid), "{ctx}: closing parent must drop copilot");
                    }
                }

                // Pause / resume_if_paused on a live AI session.
                4 => {
                    let sid = &ai_sids[rng.next_usize(ai_sids.len())];
                    if non_shared.contains_key(sid) {
                        let ticket = b.grants.lock().unwrap()[sid].ticket.clone();
                        b.change(sid, "pause").unwrap();
                        assert!(b.check(sid, &ticket, true).is_err());
                        assert!(b.check(sid, &ticket, false).is_ok());
                        assert!(!b.authorizes(sid, "mcp__yi_browser__browser_call"));
                        b.resume_if_paused(sid);
                        assert!(b.check(sid, &ticket, true).is_ok());
                        assert!(b.authorizes(sid, "mcp__yi_browser__browser_call"));
                    }
                }

                // Stop one AI session and verify ticket removal.
                5 => {
                    let sid = &ai_sids[rng.next_usize(ai_sids.len())];
                    b.change(sid, "stop").unwrap();
                    non_shared.remove(sid);
                    assert!(!b.enabled(sid));
                    assert!(!ticket_path(sid).exists());
                }

                // Close all slots targeting `pid_b` at once.
                _ => {
                    b.close_profile_slots(&pid_b).await;
                    non_shared.retain(|_, pid| pid.as_deref() != Some(pid_b.as_str()));
                    assert!(!b.has_grants_for_profile_excluding(&pid_b, None));
                }
            }

            // Invariant: `active_profile_counts` & `has_grants_for_profile_excluding` match ground truth bijectively.
            let mut expected_counts: HashMap<String, u32> = HashMap::new();
            for pid in non_shared.values().flatten() {
                *expected_counts.entry(pid.clone()).or_default() += 1;
            }
            assert_eq!(
                b.active_profile_counts(&HashSet::new()),
                expected_counts,
                "{ctx}: active_profile_counts diverged from ground truth"
            );
            for pid in [&pid_a, &pid_b] {
                let any_for_pid = expected_counts.get(pid).copied().unwrap_or(0) > 0;
                assert_eq!(
                    b.has_grants_for_profile_excluding(pid, None),
                    any_for_pid,
                    "{ctx}: has_grants_for_profile_excluding mismatch for {pid}"
                );
            }
        }

        // Legacy `configure()` persistent_profile exclusivity + allowlist ephemeral fallback.
        let mut legacy = base_settings.clone();
        legacy.browser.persistent_profile = true;
        let leg1 = format!("ch-l1-{seed}-{run_tag}");
        let leg2 = format!("ch-l2-{seed}-{run_tag}");
        b.configure(&leg1, &legacy).unwrap();
        assert!(b.grants.lock().unwrap()[&leg1].slot.is_persistent());
        assert!(b.configure(&leg2, &legacy).is_err());
        legacy.browser.allowed_domains = vec!["example.com".into()];
        b.configure(&leg2, &legacy).unwrap();
        assert!(!b.grants.lock().unwrap()[&leg2].slot.is_persistent());

        // Tear down every remaining grant and verify zero leaks.
        for sid in ai_sids.iter().chain([&leg1, &leg2]) {
            b.change(sid, "stop").unwrap();
            assert!(!ticket_path(sid).exists());
        }
        b.close_container_slot(&bs_sid).await;
        b.close_container_slot(&panel_sid).await;
        b.close_profile_slots(&pid_a).await;
        b.close_profile_slots(&pid_b).await;
        remove_container_dir(&pid_a);
        remove_container_dir(&pid_b);

        assert!(
            b.grants.lock().unwrap().is_empty(),
            "seed={seed}: leftover grants after cleanup"
        );
        assert!(
            b.active_profile_counts(&HashSet::new()).is_empty(),
            "seed={seed}: leftover profile counts after cleanup"
        );
    }
}
