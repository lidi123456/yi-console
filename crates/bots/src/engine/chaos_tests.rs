//! Deterministic seeded chaos & property tests for Bot Engine delivery liveness
//! under reordered session events, FS-03 pre-resolve races, compaction transitions,
//! broadcast bus lag storms, concurrent task turn-end events, and transient RPC failures.

use super::{now_ms, session_agent_id, Engine, Inbox, SendPhase, TurnTrust};
use crate::backend::{BoxFuture, DaemonBackend, HostInfo};
use crate::config::{BotConfig, PolicyDecision};
use crate::store::{EventDisposition, EventRow, RoutineRun, Store, TaskRow, TaskState};
use crate::ycp::protocol::{EventContent, InboxEvent, OutboxTarget, RoutingInfo, Sender, ThreadInfo};
use anyhow::Result;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, mpsc, Semaphore};
use yi_proto::methods::{EV_SESSION_EVENT, EV_SESSION_REMOVED, EV_SESSION_UPDATED};

/// Open generic agent ID used by chaos test fixtures (zero concrete built-in agent names).
const CHAOS_AGENT_ID: &str = "chaos-agent";
/// Small bounded broadcast bus capacity so lag storms trigger genuine `RecvError::Lagged`.
const BUS_CAPACITY: usize = 16;

// ---------- Deterministic PRNG (SplitMix64, zero external crates) ----------

#[derive(Debug, Clone)]
struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self {
            state: seed ^ 0x9E37_79B9_7F4A_7C15,
        }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn next_usize(&mut self, upper: usize) -> usize {
        debug_assert!(upper > 0);
        (self.next_u64() as usize) % upper
    }

    fn chance(&mut self, num: u64, den: u64) -> bool {
        (self.next_u64() % den) < num
    }

    fn pick_terminal(&mut self) -> TerminalStatus {
        match self.next_usize(10) {
            0..=6 => TerminalStatus::Idle,
            7..=8 => TerminalStatus::Error,
            _ => TerminalStatus::Exited,
        }
    }

    fn pick_trust(&mut self) -> TurnTrust {
        match self.next_usize(4) {
            0 => TurnTrust::Owner,
            1 => TurnTrust::Review,
            2 => TurnTrust::TaskReport,
            _ => TurnTrust::External,
        }
    }
}

// ---------- Simulated Daemon Backend & Event Bus ----------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TerminalStatus {
    Idle,
    Error,
    Exited,
}

impl TerminalStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Error => "error",
            Self::Exited => "exited",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SendRaceMode {
    /// Normal: `session.send` resolves Ok while the daemon session transitions to `running`.
    NormalDelayed,
    /// FS-03: `EV_SESSION_UPDATED(running)` + `EV_SESSION_UPDATED(terminal)` arrive BEFORE `session.send` resolves Ok.
    FastCompleteBeforeResolve {
        terminal: TerminalStatus,
        high_context: bool,
    },
    /// FS-03: stale pre-send `EV_SESSION_UPDATED(idle)` arrives BEFORE `session.send` resolves Ok while `WaitingStart`.
    StaleIdleBeforeResolve,
    /// FS-03: `running -> idle -> running` all arrive BEFORE `session.send` resolves Ok.
    FastRestartBeforeResolve,
    /// FS-03: `running -> idle -> running -> idle` all arrive BEFORE `session.send` resolves Ok.
    DoubleFastTurnBeforeResolve,
    /// Transient `session.send` RPC error: must roll back inbox items cleanly without silent drops.
    TransientError,
}

#[derive(Debug, Clone)]
struct TaskSimState {
    sid: String,
    status: String,
    pending_question: bool,
}

#[derive(Clone)]
struct SlowListGate {
    entered_tx: mpsc::UnboundedSender<usize>,
    release: Arc<Semaphore>,
}

struct DaemonState {
    next_sid: u32,
    bot_id: Option<String>,
    bot_sid: Option<String>,
    bot_status: String,
    bot_context_pct: f64,
    bot_compacting: bool,
    bot_turn_seq: u64,
    task_sessions: HashMap<String, TaskSimState>,
    next_send_mode: VecDeque<SendRaceMode>,
    draining: bool,
    compact_fail_next: bool,
    resync_during_send: bool,
    seed_stream_on_send: bool,
    slow_list_gate: Option<SlowListGate>,
    in_flight_sends: usize,
    in_flight_compacts: usize,
    in_flight_history: usize,
    accepted_send_texts: Vec<String>,
    transient_send_errors: usize,
    session_list_calls: usize,
    session_compact_calls: usize,
    session_history_calls: usize,
    in_flight_resync_races: usize,
    seeded_streams: usize,
}

impl Default for DaemonState {
    fn default() -> Self {
        Self {
            next_sid: 1,
            bot_id: None,
            bot_sid: None,
            bot_status: "idle".into(),
            bot_context_pct: 12.0,
            bot_compacting: false,
            bot_turn_seq: 0,
            task_sessions: HashMap::new(),
            next_send_mode: VecDeque::new(),
            draining: false,
            compact_fail_next: false,
            resync_during_send: false,
            seed_stream_on_send: false,
            slow_list_gate: None,
            in_flight_sends: 0,
            in_flight_compacts: 0,
            in_flight_history: 0,
            accepted_send_texts: Vec::new(),
            transient_send_errors: 0,
            session_list_calls: 0,
            session_compact_calls: 0,
            session_history_calls: 0,
            in_flight_resync_races: 0,
            seeded_streams: 0,
        }
    }
}

fn seed_active_stream_on(engine: &Engine, bot_id: &str, bot_name: &str, sid: &str, event_id: &str) {
    let stream = super::stream::ActiveStream {
        stream_id: format!("str_chaos_{event_id}"),
        bot_id: bot_id.to_string(),
        bot_name: bot_name.to_string(),
        session_id: sid.to_string(),
        event_id: event_id.to_string(),
        connector_id: "ext_chaos".into(),
        target: OutboxTarget::default(),
        binding_meta: json!({}),
        is_owner_dm: true,
        stream_enabled: true,
        supports_react: true,
        react_added: true,
        started_at: now_ms(),
        last_push_at: 0,
        thinking_buf: "chaos stream buffer".into(),
        tool_steps: Vec::new(),
        dirty: false,
        finalized: false,
    };
    engine
        .active_streams
        .lock()
        .unwrap()
        .insert(bot_id.to_string(), stream);
    engine
        .session_to_bot
        .lock()
        .unwrap()
        .insert(sid.to_string(), bot_id.to_string());
}

#[derive(Clone, Copy)]
enum InFlightKind {
    Send,
    Compact,
    History,
}

struct InFlightGuard<'a> {
    state: &'a Mutex<DaemonState>,
    kind: InFlightKind,
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        let mut st = self.state.lock().unwrap();
        match self.kind {
            InFlightKind::Send => st.in_flight_sends = st.in_flight_sends.saturating_sub(1),
            InFlightKind::Compact => st.in_flight_compacts = st.in_flight_compacts.saturating_sub(1),
            InFlightKind::History => st.in_flight_history = st.in_flight_history.saturating_sub(1),
        }
    }
}

struct ChaosBackend {
    dir: PathBuf,
    bus: broadcast::Sender<(String, Value)>,
    bus_sent: Arc<AtomicUsize>,
    bus_processed: Arc<AtomicUsize>,
    bus_lag_count: Arc<AtomicUsize>,
    engine: Mutex<Option<Weak<Engine>>>,
    state: Mutex<DaemonState>,
}

impl ChaosBackend {
    fn new() -> Arc<Self> {
        let dir = std::env::temp_dir().join(format!("yi-bots-chaos-{}", uuid::Uuid::new_v4().simple()));
        let _ = std::fs::create_dir_all(&dir);
        let (bus, _) = broadcast::channel(BUS_CAPACITY);
        Arc::new(Self {
            dir,
            bus,
            bus_sent: Arc::new(AtomicUsize::new(0)),
            bus_processed: Arc::new(AtomicUsize::new(0)),
            bus_lag_count: Arc::new(AtomicUsize::new(0)),
            engine: Mutex::new(None),
            state: Mutex::new(DaemonState::default()),
        })
    }

    fn attach_engine(&self, engine: &Arc<Engine>) {
        *self.engine.lock().unwrap() = Some(Arc::downgrade(engine));
    }

    fn upgrade_engine(&self) -> Option<Arc<Engine>> {
        self.engine.lock().unwrap().as_ref().and_then(Weak::upgrade)
    }

    fn publish(&self, method: &str, params: Value) {
        if self.bus.send((method.to_string(), params)).is_ok() {
            self.bus_sent.fetch_add(1, Ordering::Release);
        }
    }

    fn publish_bot_status(&self, sid: &str, bot_id: &str, status: &str, context_pct: f64) {
        self.publish(
            EV_SESSION_UPDATED,
            json!({
                "id": sid,
                "status": status,
                "contextPercent": context_pct,
                "bot": { "botId": bot_id, "role": "bot" }
            }),
        );
    }

    fn publish_compact_event(&self, sid: &str, phase: &str) {
        self.publish(
            EV_SESSION_EVENT,
            json!({
                "sessionId": sid,
                "event": {
                    "kind": "compact",
                    "phase": phase,
                    "trigger": "auto"
                }
            }),
        );
    }

    /// Flood the bounded broadcast channel synchronously so earlier buffered events are overwritten
    /// and the subscriber genuinely receives `RecvError::Lagged`.
    fn publish_lag_storm(&self, sid: &str, count: usize) {
        for i in 0..count {
            self.publish(
                EV_SESSION_EVENT,
                json!({
                    "sessionId": sid,
                    "event": {
                        "kind": "thinking_delta",
                        "delta": format!("storm-{i}")
                    }
                }),
            );
        }
    }

    fn publish_task_status(
        &self,
        task_id: &str,
        task_sid: &str,
        bot_id: &str,
        status: &str,
        pending_question: bool,
    ) {
        let pending = if pending_question {
            json!({ "question": true, "title": "Chaos clarification needed" })
        } else {
            Value::Null
        };
        self.publish(
            EV_SESSION_UPDATED,
            json!({
                "id": task_sid,
                "status": status,
                "pending": pending,
                "bot": { "botId": bot_id, "role": "task", "taskId": task_id }
            }),
        );
    }

    fn arm_send_mode(&self, mode: SendRaceMode) {
        self.state.lock().unwrap().next_send_mode.push_back(mode);
    }

    fn set_compact_fail_next(&self, fail: bool) {
        self.state.lock().unwrap().compact_fail_next = fail;
    }

    fn set_resync_during_send(&self, enable: bool) {
        self.state.lock().unwrap().resync_during_send = enable;
    }

    fn set_seed_stream_on_send(&self, enable: bool) {
        self.state.lock().unwrap().seed_stream_on_send = enable;
    }

    fn set_draining(&self, draining: bool) {
        let mut st = self.state.lock().unwrap();
        st.draining = draining;
        if draining {
            st.next_send_mode.clear();
            st.compact_fail_next = false;
            st.resync_during_send = false;
            st.seed_stream_on_send = false;
        }
    }

    fn pending_send_modes_len(&self) -> usize {
        self.state.lock().unwrap().next_send_mode.len()
    }

    fn compact_calls(&self) -> usize {
        self.state.lock().unwrap().session_compact_calls
    }

    fn in_flight_resync_races(&self) -> usize {
        self.state.lock().unwrap().in_flight_resync_races
    }

    fn seeded_streams(&self) -> usize {
        self.state.lock().unwrap().seeded_streams
    }

    fn register_task(&self, task_id: &str, task_sid: &str) {
        self.state.lock().unwrap().task_sessions.insert(
            task_id.to_string(),
            TaskSimState {
                sid: task_sid.to_string(),
                status: "idle".into(),
                pending_question: false,
            },
        );
    }

    fn bus_caught_up(&self) -> bool {
        self.bus_processed.load(Ordering::Acquire) >= self.bus_sent.load(Ordering::Acquire)
    }

    fn accepted_corpus(&self) -> String {
        self.state.lock().unwrap().accepted_send_texts.join("\n")
    }

    fn list_calls(&self) -> usize {
        self.state.lock().unwrap().session_list_calls
    }

    fn snapshot_debug(&self) -> String {
        let st = self.state.lock().unwrap();
        format!(
            "daemon={{status:{}, ctx:{:.1}, compacting:{}, turn_seq:{}, in_flight:(send={},compact={},hist={}), sends_ok:{}, send_errs:{}, list_calls:{}, compact_calls:{}, hist_calls:{}, resync_races:{}, seeded_streams:{}, bus:(sent={},proc={},lags={})}}",
            st.bot_status,
            st.bot_context_pct,
            st.bot_compacting,
            st.bot_turn_seq,
            st.in_flight_sends,
            st.in_flight_compacts,
            st.in_flight_history,
            st.accepted_send_texts.len(),
            st.transient_send_errors,
            st.session_list_calls,
            st.session_compact_calls,
            st.session_history_calls,
            st.in_flight_resync_races,
            st.seeded_streams,
            self.bus_sent.load(Ordering::Acquire),
            self.bus_processed.load(Ordering::Acquire),
            self.bus_lag_count.load(Ordering::Acquire),
        )
    }
}

impl Drop for ChaosBackend {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl DaemonBackend for ChaosBackend {
    fn host_info(&self) -> HostInfo {
        HostInfo {
            id: "local".into(),
            name: "Chaos Test Host".into(),
            home: self.dir.display().to_string(),
            os: std::env::consts::OS.into(),
            arch: std::env::consts::ARCH.into(),
            computer_use: false,
            browser_use: false,
            agents: vec![json!({
                "id": CHAOS_AGENT_ID,
                "enabled": true,
                "available": true,
                "capabilities": {
                    "mcp": true,
                    "slashCommands": { "skillAtZero": true }
                }
            })],
            tools: vec![json!({
                "kind": CHAOS_AGENT_ID,
                "installed": true,
                "available": true
            })],
        }
    }

    fn data_dir(&self) -> PathBuf {
        self.dir.clone()
    }

    fn call<'a>(&'a self, method: &'a str, params: Value) -> BoxFuture<'a, Result<Value>> {
        match method {
            "session.create" => {
                let mut st = self.state.lock().unwrap();
                let id = format!("sess_chaos_{}", st.next_sid);
                st.next_sid += 1;
                let agent = session_agent_id(&params).unwrap_or_else(|| CHAOS_AGENT_ID.into());
                if params["bot"]["role"].as_str() == Some("bot") {
                    if let Some(bid) = params["bot"]["botId"].as_str() {
                        st.bot_id = Some(bid.to_string());
                    }
                    st.bot_sid = Some(id.clone());
                    st.bot_status = "idle".into();
                    st.bot_context_pct = 12.0;
                    st.bot_compacting = false;
                }
                let resp = json!({
                    "id": id,
                    "agent": agent,
                    "tool": agent,
                    "cwd": params["cwd"],
                    "status": "idle"
                });
                Box::pin(async move { Ok(resp) })
            }
            "session.setSystemPrompt" => Box::pin(async move {
                Ok(json!({
                    "status": "idle",
                    "agent": CHAOS_AGENT_ID,
                    "tool": CHAOS_AGENT_ID
                }))
            }),
            "session.setBot" => Box::pin(async move { Ok(json!({ "status": "idle" })) }),
            "session.send" => Box::pin(async move {
                let sid = params["sessionId"].as_str().unwrap_or("").to_string();
                let text = params["text"].as_str().unwrap_or("").to_string();
                let (bot_id, mode, do_in_flight_resync, do_seed_stream) = {
                    let mut st = self.state.lock().unwrap();
                    if st.bot_sid.as_deref() != Some(sid.as_str()) {
                        return Ok(json!({ "ok": true }));
                    }
                    st.in_flight_sends += 1;
                    let mode = if st.draining {
                        SendRaceMode::NormalDelayed
                    } else {
                        st.next_send_mode
                            .pop_front()
                            .unwrap_or(SendRaceMode::NormalDelayed)
                    };
                    let resync_during = !st.draining && st.resync_during_send;
                    let seed_stream = !st.draining && st.seed_stream_on_send;
                    (
                        st.bot_id.clone().unwrap_or_default(),
                        mode,
                        resync_during,
                        seed_stream,
                    )
                };
                let _guard = InFlightGuard {
                    state: &self.state,
                    kind: InFlightKind::Send,
                };

                let res = match mode {
                    SendRaceMode::TransientError => {
                        tokio::task::yield_now().await;
                        self.state.lock().unwrap().transient_send_errors += 1;
                        Err(anyhow::anyhow!("simulated transient session.send error"))
                    }
                    SendRaceMode::NormalDelayed => {
                        let should_yield = {
                            let mut st = self.state.lock().unwrap();
                            st.accepted_send_texts.push(text);
                            st.bot_status = "running".into();
                            st.bot_turn_seq += 1;
                            !st.draining
                        };
                        if should_yield {
                            tokio::task::yield_now().await;
                        }
                        Ok(json!({ "ok": true }))
                    }
                    SendRaceMode::FastCompleteBeforeResolve {
                        terminal,
                        high_context,
                    } => {
                        let ctx = if high_context { 85.0 } else { 20.0 };
                        {
                            let mut st = self.state.lock().unwrap();
                            st.accepted_send_texts.push(text);
                            st.bot_status = terminal.as_str().into();
                            st.bot_context_pct = ctx;
                            st.bot_turn_seq += 1;
                        }
                        if let Some(eng) = self.upgrade_engine() {
                            eng.observe(
                                EV_SESSION_UPDATED,
                                &json!({
                                    "id": sid,
                                    "status": "running",
                                    "bot": { "botId": bot_id, "role": "bot" }
                                }),
                            );
                            eng.observe(
                                EV_SESSION_UPDATED,
                                &json!({
                                    "id": sid,
                                    "status": terminal.as_str(),
                                    "contextPercent": ctx,
                                    "bot": { "botId": bot_id, "role": "bot" }
                                }),
                            );
                        }
                        Ok(json!({ "ok": true }))
                    }
                    SendRaceMode::StaleIdleBeforeResolve => {
                        {
                            let mut st = self.state.lock().unwrap();
                            st.accepted_send_texts.push(text);
                            st.bot_status = "running".into();
                            st.bot_turn_seq += 1;
                        }
                        if let Some(eng) = self.upgrade_engine() {
                            // Stale pre-send idle arrives BEFORE `running` while WaitingStart.
                            eng.observe(
                                EV_SESSION_UPDATED,
                                &json!({
                                    "id": sid,
                                    "status": "idle",
                                    "contextPercent": 95.0,
                                    "bot": { "botId": bot_id, "role": "bot" }
                                }),
                            );
                            if do_in_flight_resync {
                                eng.on_bus_lagged();
                            }
                        }
                        tokio::task::yield_now().await;
                        Ok(json!({ "ok": true }))
                    }
                    SendRaceMode::FastRestartBeforeResolve => {
                        {
                            let mut st = self.state.lock().unwrap();
                            st.accepted_send_texts.push(text);
                            st.bot_status = "running".into();
                            st.bot_context_pct = 95.0;
                            st.bot_turn_seq += 1;
                        }
                        if let Some(eng) = self.upgrade_engine() {
                            eng.observe(
                                EV_SESSION_UPDATED,
                                &json!({
                                    "id": sid,
                                    "status": "running",
                                    "bot": { "botId": bot_id, "role": "bot" }
                                }),
                            );
                            eng.observe(
                                EV_SESSION_UPDATED,
                                &json!({
                                    "id": sid,
                                    "status": "idle",
                                    "contextPercent": 95.0,
                                    "bot": { "botId": bot_id, "role": "bot" }
                                }),
                            );
                            eng.observe(
                                EV_SESSION_UPDATED,
                                &json!({
                                    "id": sid,
                                    "status": "running",
                                    "bot": { "botId": bot_id, "role": "bot" }
                                }),
                            );
                        }
                        Ok(json!({ "ok": true }))
                    }
                    SendRaceMode::DoubleFastTurnBeforeResolve => {
                        {
                            let mut st = self.state.lock().unwrap();
                            st.accepted_send_texts.push(text);
                            st.bot_status = "idle".into();
                            st.bot_context_pct = 18.0;
                            st.bot_turn_seq += 1;
                        }
                        if let Some(eng) = self.upgrade_engine() {
                            for (status, ctx) in [
                                ("running", None),
                                ("idle", Some(25.0)),
                                ("running", None),
                                ("idle", Some(18.0)),
                            ] {
                                let mut payload = json!({
                                    "id": sid,
                                    "status": status,
                                    "bot": { "botId": bot_id, "role": "bot" }
                                });
                                if let Some(c) = ctx {
                                    payload["contextPercent"] = json!(c);
                                }
                                eng.observe(EV_SESSION_UPDATED, &payload);
                            }
                        }
                        Ok(json!({ "ok": true }))
                    }
                };

                if do_in_flight_resync {
                    if let Some(eng) = self.upgrade_engine() {
                        let phase_before = eng
                            .bots
                            .lock()
                            .unwrap()
                            .get(&bot_id)
                            .map(|rt| (rt.sending, rt.send_phase.clone()));
                        assert!(
                            matches!(phase_before, Some((true, _))),
                            "in-flight resync race must observe rt.sending == true, got {phase_before:?}"
                        );
                        eng.resync_session_states().await;
                        let phase_after = eng
                            .bots
                            .lock()
                            .unwrap()
                            .get(&bot_id)
                            .map(|rt| (rt.sending, rt.send_phase.clone()));
                        assert_eq!(
                            phase_before, phase_after,
                            "resync_session_states during rt.sending == true must not mutate send_phase"
                        );
                        self.state.lock().unwrap().in_flight_resync_races += 1;
                    }
                }

                if do_seed_stream {
                    if let Some(eng) = self.upgrade_engine() {
                        let seq = {
                            let mut st = self.state.lock().unwrap();
                            st.seeded_streams += 1;
                            st.seeded_streams
                        };
                        seed_active_stream_on(
                            &eng,
                            &bot_id,
                            "Chaos Bot",
                            &sid,
                            &format!("ev_stream_{seq}"),
                        );
                        assert!(
                            eng.active_streams.lock().unwrap().contains_key(&bot_id),
                            "seeded active stream must be present before send returns"
                        );
                        assert_eq!(
                            eng.session_to_bot
                                .lock()
                                .unwrap()
                                .get(&sid)
                                .map(String::as_str),
                            Some(bot_id.as_str()),
                            "seeded session_to_bot mapping must be present before send returns"
                        );
                    }
                }

                res
            }),
            "session.compact" => Box::pin(async move {
                let sid = params["sessionId"].as_str().unwrap_or("").to_string();
                let (should_fail, bot_id) = {
                    let mut st = self.state.lock().unwrap();
                    st.session_compact_calls += 1;
                    st.in_flight_compacts += 1;
                    let fail = !st.draining && std::mem::take(&mut st.compact_fail_next);
                    (fail, st.bot_id.clone().unwrap_or_default())
                };
                let _guard = InFlightGuard {
                    state: &self.state,
                    kind: InFlightKind::Compact,
                };
                tokio::task::yield_now().await;
                if should_fail {
                    return Err(anyhow::anyhow!("simulated transient session.compact error"));
                }
                {
                    let mut st = self.state.lock().unwrap();
                    st.bot_compacting = true;
                    st.bot_status = "running".into();
                    st.bot_turn_seq += 1;
                }
                self.publish_compact_event(&sid, "start");
                self.publish_bot_status(&sid, &bot_id, "running", 85.0);
                Ok(json!({ "ok": true }))
            }),
            "session.list" => Box::pin(async move {
                let (call_no, gate) = {
                    let mut st = self.state.lock().unwrap();
                    st.session_list_calls += 1;
                    (st.session_list_calls, st.slow_list_gate.clone())
                };
                if let Some(g) = gate {
                    let _ = g.entered_tx.send(call_no);
                    if let Ok(permit) = g.release.acquire().await {
                        permit.forget();
                    }
                }
                let list = {
                    let st = self.state.lock().unwrap();
                    let mut out = Vec::new();
                    if let (Some(bid), Some(bsid)) = (st.bot_id.as_deref(), st.bot_sid.as_deref()) {
                        out.push(json!({
                            "id": bsid,
                            "status": st.bot_status,
                            "contextPercent": st.bot_context_pct,
                            "bot": { "botId": bid, "role": "bot" }
                        }));
                        for (tid, ts) in &st.task_sessions {
                            let pending = if ts.pending_question {
                                json!({ "question": true, "title": "Chaos clarification needed" })
                            } else {
                                Value::Null
                            };
                            out.push(json!({
                                "id": ts.sid,
                                "status": ts.status,
                                "pending": pending,
                                "bot": { "botId": bid, "role": "task", "taskId": tid }
                            }));
                        }
                    }
                    out
                };
                Ok(Value::Array(list))
            }),
            "session.history" => Box::pin(async move {
                {
                    let mut st = self.state.lock().unwrap();
                    st.session_history_calls += 1;
                    st.in_flight_history += 1;
                }
                let _guard = InFlightGuard {
                    state: &self.state,
                    kind: InFlightKind::History,
                };
                tokio::task::yield_now().await;
                Ok(json!({
                    "events": [
                        { "kind": "assistant_text", "text": "Chaos task completed work item." }
                    ]
                }))
            }),
            _ => Box::pin(async move { Ok(json!({ "ok": true })) }),
        }
    }

    fn emit_bot_event(&self, _event: Value) {}
}

// ---------- Harness Setup, Bus Consumer & Quiescence Verifier ----------

struct BotRtSnapshot {
    status: Option<String>,
    compacting: bool,
    sending: bool,
    starting: bool,
    send_phase: SendPhase,
    inbox_len: usize,
    turn_events: Vec<String>,
    turn_runs: Vec<String>,
    turn_workspaces_len: usize,
    turn_reviewing: Vec<String>,
    turn_rule_policy: Option<PolicyDecision>,
    turn_allowed_task_modes: Vec<String>,
    turn_look_around: bool,
    turn_trust: TurnTrust,
}

struct ChaosHarness {
    engine: Arc<Engine>,
    backend: Arc<ChaosBackend>,
    bot: BotConfig,
    bot_sid: String,
    bus_handle: tokio::task::JoinHandle<()>,
}

impl ChaosHarness {
    async fn new(seed: u64, compact_at: u32) -> Self {
        let backend = ChaosBackend::new();
        let store = Store::open_memory().expect("in-memory sqlite store");
        let engine = Engine::new(backend.clone(), store);
        backend.attach_engine(&engine);

        // Subscribe to the bounded broadcast bus BEFORE creating bots or sending events,
        // mirroring `yi-agentd/src/main.rs`.
        let mut rx = backend.bus.subscribe();
        let eng_bus = engine.clone();
        let processed = backend.bus_processed.clone();
        let lag_count = backend.bus_lag_count.clone();
        let bus_handle = tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok((method, params)) => {
                        if matches!(
                            method.as_str(),
                            EV_SESSION_UPDATED | EV_SESSION_REMOVED | EV_SESSION_EVENT
                        ) {
                            eng_bus.observe(&method, &params);
                        }
                        processed.fetch_add(1, Ordering::Release);
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        lag_count.fetch_add(1, Ordering::AcqRel);
                        processed.fetch_add(skipped as usize, Ordering::Release);
                        eng_bus.on_bus_lagged();
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });

        let mut base = engine
            .command("bots.defaults", json!({}))
            .await
            .expect("bots.defaults")["config"]
            .clone();
        base["name"] = json!(format!("Chaos Bot {seed}"));
        base["compactAt"] = json!(compact_at);
        base["tidyUp"] = json!({ "enabled": false, "schedule": "night" });
        base["lookAround"] = json!({ "enabled": false, "schedule": "weekdays-4h", "focus": "" });
        base["owners"] = json!([{ "connectorId": "ext_chaos", "ids": ["u_owner"] }]);

        let created = engine
            .command("bots.create", json!({ "config": base }))
            .await
            .expect("bots.create");
        let bot: BotConfig = serde_json::from_value(created["config"].clone()).expect("BotConfig");
        let bot_sid = created["session"]["sessionId"]
            .as_str()
            .expect("bot sessionId")
            .to_string();

        engine
            .command(
                "connectors.create",
                json!({
                    "id": "ext_chaos",
                    "name": "Chaos Connector",
                    "mode": "standalone",
                    "bindings": [{
                        "botId": bot.id,
                        "enabled": true,
                        "scopes": ["inbox:write", "outbox:write"]
                    }]
                }),
            )
            .await
            .expect("connectors.create");

        Self {
            engine,
            backend,
            bot,
            bot_sid,
            bus_handle,
        }
    }

    fn spawn_active_task(&self, task_id: &str, task_sid: &str, title: &str) {
        let row = TaskRow {
            id: task_id.to_string(),
            bot_id: self.bot.id.clone(),
            host: "local".into(),
            session_id: Some(task_sid.to_string()),
            state: TaskState::Working,
            title: title.to_string(),
            threads: vec![format!("task_thread_{task_id}")],
            created_at: now_ms(),
            started_at: Some(now_ms()),
            ..Default::default()
        };
        self.engine
            .store
            .spawn(&row, &[], None)
            .expect("spawn active chaos task");
        self.backend.register_task(task_id, task_sid);
    }

    fn bot_is_sending(&self) -> bool {
        self.engine
            .bots
            .lock()
            .unwrap()
            .get(&self.bot.id)
            .is_some_and(|rt| rt.sending)
    }

    fn seed_active_stream(&self, event_id: &str) {
        seed_active_stream_on(&self.engine, &self.bot.id, &self.bot.name, &self.bot_sid, event_id);
    }

    fn snapshot_rt(&self) -> BotRtSnapshot {
        let bots = self.engine.bots.lock().unwrap();
        let rt = bots.get(&self.bot.id).expect("bot runtime state present");
        BotRtSnapshot {
            status: rt.status.clone(),
            compacting: rt.compacting,
            sending: rt.sending,
            starting: rt.starting,
            send_phase: rt.send_phase.clone(),
            inbox_len: rt.inbox.len(),
            turn_events: rt.turn_events.clone(),
            turn_runs: rt.turn_runs.clone(),
            turn_workspaces_len: rt.turn_workspaces.len(),
            turn_reviewing: rt.turn_reviewing.clone(),
            turn_rule_policy: rt.turn_rule_policy,
            turn_allowed_task_modes: rt.turn_allowed_task_modes.clone(),
            turn_look_around: rt.turn_look_around,
            turn_trust: rt.turn_trust,
        }
    }

    fn rt_debug(&self) -> String {
        let bots = self.engine.bots.lock().unwrap();
        let resync = self.engine.resync_state.load(Ordering::Acquire);
        let task_busy_len = self.engine.task_busy.lock().unwrap().len();
        let db_inbox_len = self.engine.store.load_inbox().map(|v| v.len()).unwrap_or(usize::MAX);
        match bots.get(&self.bot.id) {
            Some(rt) => format!(
                "rt={{status:{:?}, ctx:{:?}, sending:{}, starting:{}, compacting:{}, send_phase:{:?}, inbox:{}, db_inbox:{}, turn_events:{}, turn_runs:{}, resync_state:{}, task_busy:{}, err:{:?}}}",
                rt.status,
                rt.context,
                rt.sending,
                rt.starting,
                rt.compacting,
                rt.send_phase,
                rt.inbox.len(),
                db_inbox_len,
                rt.turn_events.len(),
                rt.turn_runs.len(),
                resync,
                task_busy_len,
                rt.error,
            ),
            None => format!("rt=<none>, resync_state={resync}, task_busy={task_busy_len}"),
        }
    }

    fn is_engine_quiescent(&self) -> bool {
        let daemon_idle = {
            let st = self.backend.state.lock().unwrap();
            st.in_flight_sends == 0
                && st.in_flight_compacts == 0
                && st.in_flight_history == 0
                && st.bot_status != "running"
                && !st.bot_compacting
                && st
                    .task_sessions
                    .values()
                    .all(|t| t.status != "running" && !t.pending_question)
        };
        if !daemon_idle || !self.backend.bus_caught_up() {
            return false;
        }
        if self.engine.resync_state.load(Ordering::Acquire) != 0 {
            return false;
        }
        if !self.engine.task_busy.lock().unwrap().is_empty() {
            return false;
        }
        let rt_idle = {
            let bots = self.engine.bots.lock().unwrap();
            match bots.get(&self.bot.id) {
                Some(rt) => {
                    !rt.sending
                        && !rt.starting
                        && !rt.compacting
                        && rt.send_phase == SendPhase::Idle
                        && rt.status.as_deref() != Some("running")
                        && rt.inbox.is_empty()
                        && rt.turn_events.is_empty()
                        && rt.turn_runs.is_empty()
                }
                None => true,
            }
        };
        rt_idle
            && self
                .engine
                .store
                .load_inbox()
                .map(|rows| rows.is_empty())
                .unwrap_or(false)
    }

    /// Faithfully settle the simulated daemon (finishing any running daemon turns/compactions/tasks)
    /// and wait with a bounded deadline for the Bot Engine to drain naturally.
    /// Never mutates `Engine.bots` or `Engine.resync_state` directly.
    async fn settle_and_assert_invariants(
        &self,
        seed: u64,
        rng: &mut SplitMix64,
        expected_markers: &[String],
        filtered_noise_markers: &[String],
        trace: &[String],
    ) {
        self.backend.set_draining(true);

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut iter = 0usize;
        let mut stable_quiescent_polls = 0usize;
        let mut transient_retry_passes = 0usize;

        while Instant::now() < deadline {
            iter += 1;
            // Give spawned bus consumer, resync, deliver, and turn_ended tasks scheduling turns.
            for _ in 0..3 {
                tokio::task::yield_now().await;
            }

            // 1. Settle any active simulated daemon work (compaction, bot turn, task turns).
            let bot_sending = self.bot_is_sending();
            let (settle_compact, settle_bot_turn, tasks_to_settle, had_transient_err, daemon_busy) = {
                let mut st = self.backend.state.lock().unwrap();
                let busy_rpc = st.in_flight_sends > 0 || st.in_flight_compacts > 0;
                let mut compact_done = false;
                let mut bot_term: Option<TerminalStatus> = None;
                let mut tasks_done = Vec::new();

                if !busy_rpc && !bot_sending {
                    if st.bot_compacting {
                        st.bot_compacting = false;
                        st.bot_context_pct = 15.0;
                        st.bot_status = "idle".into();
                        compact_done = true;
                    } else if st.bot_status == "running" {
                        let term = rng.pick_terminal();
                        st.bot_status = term.as_str().into();
                        st.bot_context_pct = 15.0;
                        bot_term = Some(term);
                    }
                }
                for (tid, ts) in st.task_sessions.iter_mut() {
                    if ts.status == "running" || ts.pending_question {
                        let task_term = if rng.chance(1, 5) { "error" } else { "idle" };
                        ts.status = task_term.into();
                        ts.pending_question = false;
                        tasks_done.push((tid.clone(), ts.sid.clone(), task_term));
                    }
                }
                let still_busy = st.in_flight_sends > 0
                    || st.in_flight_compacts > 0
                    || st.in_flight_history > 0
                    || st.bot_status == "running"
                    || st.bot_compacting;
                (compact_done, bot_term, tasks_done, st.transient_send_errors > 0, still_busy)
            };

            if settle_compact {
                self.backend.publish_compact_event(&self.bot_sid, "done");
                self.backend
                    .publish_bot_status(&self.bot_sid, &self.bot.id, "idle", 15.0);
                stable_quiescent_polls = 0;
            }
            if let Some(term) = settle_bot_turn {
                self.backend
                    .publish_bot_status(&self.bot_sid, &self.bot.id, term.as_str(), 15.0);
                stable_quiescent_polls = 0;
            }
            for (tid, tsid, status) in tasks_to_settle {
                self.backend
                    .publish_task_status(&tid, &tsid, &self.bot.id, status, false);
                stable_quiescent_polls = 0;
            }

            // 2. If transient `session.send` RPC errors rolled items back to `rt.inbox`,
            //    simulate periodic `tick()` delivery retry once the daemon is idle and caught up.
            //    Note: `deliver()` is a strict no-op if `rt` is wedged (`running`/`compacting`/`sending`).
            if had_transient_err
                && !daemon_busy
                && self.backend.bus_caught_up()
                && self.engine.resync_state.load(Ordering::Acquire) == 0
                && transient_retry_passes < 4
            {
                let has_inbox = self
                    .engine
                    .bots
                    .lock()
                    .unwrap()
                    .get(&self.bot.id)
                    .is_some_and(|rt| !rt.inbox.is_empty());
                if has_inbox {
                    transient_retry_passes += 1;
                    self.engine.deliver(&self.bot.id).await;
                    stable_quiescent_polls = 0;
                }
            }

            // 3. Require multiple consecutive quiescent yields so late spawned `turn_ended` /
            //    `spawn_post_turn_followup` tasks cannot hide behind a single poll.
            if self.is_engine_quiescent() {
                stable_quiescent_polls += 1;
                if stable_quiescent_polls >= 4 {
                    break;
                }
            } else {
                stable_quiescent_polls = 0;
                if iter > 64 {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            }
        }

        let diag = || {
            format!(
                "seed={seed}\n{}\n{}\ntrace:\n  {}",
                self.rt_debug(),
                self.backend.snapshot_debug(),
                trace.join("\n  ")
            )
        };

        // ---- Invariant 3a: Zero permanent wedges ----
        // Snapshot owned `BotRt` fields and drop `self.engine.bots` BEFORE calling `diag()`
        // (which locks `self.engine.bots` via `rt_debug()`), avoiding any self-deadlock on failure.
        let rt = self.snapshot_rt();
        assert_eq!(
            self.engine.resync_state.load(Ordering::Acquire),
            0,
            "resync_state wedged non-zero after quiescence\n{}",
            diag()
        );
        assert_ne!(
            rt.status.as_deref(),
            Some("running"),
            "bot permanently wedged in running status\n{}",
            diag()
        );
        assert!(
            !rt.compacting,
            "bot permanently wedged with compacting=true\n{}",
            diag()
        );
        assert!(
            !rt.sending,
            "bot permanently wedged with sending=true\n{}",
            diag()
        );
        assert!(
            !rt.starting,
            "bot permanently wedged with starting=true\n{}",
            diag()
        );
        assert_eq!(
            rt.send_phase,
            SendPhase::Idle,
            "bot permanently wedged with non-Idle send_phase\n{}",
            diag()
        );

        // ---- Invariant 3b: Zero silent message drops ----
        assert_eq!(
            rt.inbox_len,
            0,
            "undelivered items remained in rt.inbox ({} left)\n{}",
            rt.inbox_len,
            diag()
        );

        // ---- Invariant 3c: Zero leaked turn buffers ----
        assert!(
            rt.turn_events.is_empty(),
            "leaked turn_events after quiescence: {:?}\n{}",
            rt.turn_events,
            diag()
        );
        assert!(
            rt.turn_runs.is_empty(),
            "leaked turn_runs after quiescence: {:?}\n{}",
            rt.turn_runs,
            diag()
        );
        assert_eq!(
            rt.turn_workspaces_len,
            0,
            "leaked turn_workspaces after quiescence ({} left)\n{}",
            rt.turn_workspaces_len,
            diag()
        );
        assert!(
            rt.turn_reviewing.is_empty(),
            "leaked turn_reviewing after quiescence: {:?}\n{}",
            rt.turn_reviewing,
            diag()
        );
        assert!(
            rt.turn_rule_policy.is_none(),
            "leaked turn_rule_policy after quiescence: {:?}\n{}",
            rt.turn_rule_policy,
            diag()
        );
        assert!(
            rt.turn_allowed_task_modes.is_empty(),
            "leaked turn_allowed_task_modes after quiescence: {:?}\n{}",
            rt.turn_allowed_task_modes,
            diag()
        );
        assert!(
            !rt.turn_look_around,
            "leaked turn_look_around after quiescence\n{}",
            diag()
        );
        assert_eq!(
            rt.turn_trust,
            TurnTrust::Owner,
            "turn_trust did not reset to Owner after quiescence\n{}",
            diag()
        );

        // Persisted SQLite `bot_inbox` must also be empty.
        let persisted_inbox = self.engine.store.load_inbox().expect("load_inbox");
        assert!(
            persisted_inbox.is_empty(),
            "persisted bot_inbox not empty ({} rows)\n{}",
            persisted_inbox.len(),
            diag()
        );

        // Every accepted message marker must appear in accepted `session.send` payloads.
        let corpus = self.backend.accepted_corpus();
        for marker in expected_markers {
            assert!(
                corpus.contains(marker),
                "silent message drop: expected marker `{marker}` missing from accepted session.send payloads\n{}",
                diag()
            );
        }
        // Filtered noise must never wake or be sent to the Bot.
        for noise in filtered_noise_markers {
            assert!(
                !corpus.contains(noise),
                "filtered noise marker `{noise}` unexpectedly delivered to Bot\n{}",
                diag()
            );
        }

        // ---- Invariant 3d: Zero leaked streams or task_busy flags ----
        let task_busy_empty = self.engine.task_busy.lock().unwrap().is_empty();
        let active_streams_empty = self.engine.active_streams.lock().unwrap().is_empty();
        let session_to_bot_empty = self.engine.session_to_bot.lock().unwrap().is_empty();
        assert!(
            task_busy_empty,
            "leaked task_busy entries after quiescence\n{}",
            diag()
        );
        assert!(
            active_streams_empty,
            "leaked active_streams after quiescence\n{}",
            diag()
        );
        assert!(
            session_to_bot_empty,
            "leaked session_to_bot entries after quiescence\n{}",
            diag()
        );
    }

    async fn shutdown_clean(self) {
        let lists_before = self.backend.list_calls();
        self.engine.shutdown();
        self.engine.on_bus_lagged();
        tokio::task::yield_now().await;
        assert_eq!(
            self.engine.resync_state.load(Ordering::Acquire),
            0,
            "post-shutdown on_bus_lagged must keep resync_state == 0"
        );
        assert_eq!(
            self.backend.list_calls(),
            lists_before,
            "post-shutdown on_bus_lagged must not trigger session.list"
        );
        self.bus_handle.abort();
        let _ = self.bus_handle.await;
    }
}

fn make_inbox_event(
    seed: u64,
    seq: usize,
    bot_id: &str,
    channel_type: &str,
    sender_id: &str,
    sender_role: &str,
    addressed: bool,
    text: String,
) -> InboxEvent {
    InboxEvent {
        event_id: format!("ev_s{seed}_{seq}"),
        source: Some("ext_chaos".into()),
        event_type: "im.message.created".into(),
        occurred_at: now_ms(),
        bot_id: Some(bot_id.to_string()),
        thread: ThreadInfo {
            id: format!("{channel_type}:ch_{}", seq % 4),
            channel_id: Some(format!("ch_{}", seq % 4)),
            channel_type: channel_type.into(),
            channel_name: Some(format!("Chaos {channel_type}")),
            reply_to_id: None,
            is_thread_scoped: false,
        },
        sender: Sender {
            id: sender_id.into(),
            name: Some(format!("Sender {sender_id}")),
            role: sender_role.into(),
            meta: json!({}),
        },
        routing: RoutingInfo {
            addressed,
            ..Default::default()
        },
        content: EventContent {
            text,
            format: "plain".into(),
            attachments: vec![],
        },
        url: None,
        meta: json!({}),
    }
}

// ---------- Test 1: Multi-Seed Deterministic Chaos Property Suite (40 seeds x 32 steps) ----------

#[tokio::test]
async fn chaos_bot_delivery_liveness_across_reordered_events_and_lag_storms() {
    const SEEDS: u64 = 40;
    const STEPS_PER_SEED: usize = 32;

    for seed in 1..=SEEDS {
        let mut rng = SplitMix64::new(seed);
        let compact_at = if rng.chance(1, 2) { 65 } else { 70 };
        let h = ChaosHarness::new(seed, compact_at).await;
        let task_id = format!("task_chaos_s{seed}");
        let task_sid = format!("sess_task_s{seed}");
        h.spawn_active_task(&task_id, &task_sid, "Chaos Worker Task");

        let mut expected_markers: Vec<String> = Vec::new();
        let mut filtered_noise_markers: Vec<String> = Vec::new();
        let mut trace: Vec<String> = Vec::with_capacity(STEPS_PER_SEED + 2);
        let mut msg_seq = 0usize;

        for step in 0..STEPS_PER_SEED {
            let op = rng.next_usize(100);
            match op {
                // 0..22: External inbound message via `ycp_inbox_push` across varied channels & roles.
                0..=21 => {
                    msg_seq += 1;
                    let variant = rng.next_usize(5);
                    let marker = format!("[CHAOS_YCP s={seed} seq={msg_seq}]");
                    let (ch_type, sender_id, role, addressed) = match variant {
                        0 => ("dm", "u_owner", "owner", true),
                        1 => ("group", "u_alice", "user", true),
                        2 => ("topic", "u_bob", "user", true),
                        3 => ("webhook", "u_ci", "user", true),
                        _ => ("group", "u_chatter", "user", false), // L1 ambient noise -> Record (filtered)
                    };
                    let ev = make_inbox_event(
                        seed,
                        msg_seq,
                        &h.bot.id,
                        ch_type,
                        sender_id,
                        role,
                        addressed,
                        format!("{marker} payload channel={ch_type}"),
                    );
                    let res = h.engine.ycp_inbox_push("ext_chaos", vec![ev]).await;
                    let status = res.first().map(|r| r.status.as_str()).unwrap_or("none");
                    if status == "accepted" {
                        expected_markers.push(marker);
                    } else if status == "filtered" {
                        filtered_noise_markers.push(marker);
                    }
                    trace.push(format!("step={step} ycp_push({ch_type},{role},addr={addressed})->{status}"));
                }

                // 22..38: Direct inbox enqueue with varied TurnTrust, optional EventRow/RoutineRun/rule_policy.
                22..=37 => {
                    msg_seq += 1;
                    let trust = rng.pick_trust();
                    let marker = format!("[CHAOS_INBOX s={seed} seq={msg_seq}]");
                    let attach_ev = rng.chance(1, 2);
                    let attach_run = rng.chance(1, 3);
                    let mut events = Vec::new();
                    if attach_ev {
                        let ev_id = format!("ev_dir_s{seed}_{msg_seq}");
                        let row = EventRow {
                            id: ev_id.clone(),
                            connector_id: "ext_chaos".into(),
                            bot_id: h.bot.id.clone(),
                            event_key: format!("k_dir_s{seed}_{msg_seq}"),
                            event_type: "im.message.created".into(),
                            text: marker.clone(),
                            at: now_ms(),
                            disposition: EventDisposition::Queued,
                            ..Default::default()
                        };
                        h.engine
                            .store
                            .add_event_with_inbox(&row, None, now_ms())
                            .expect("seed direct EventRow");
                        events.push(ev_id);
                    }
                    let run_id = if attach_run {
                        let rid = format!("run_s{seed}_{msg_seq}");
                        h.engine
                            .store
                            .save_run(&RoutineRun {
                                id: rid.clone(),
                                bot_id: h.bot.id.clone(),
                                routine_id: "rt_chaos".into(),
                                name: "Chaos Routine".into(),
                                state: "queued".into(),
                                started_at: now_ms(),
                                ..Default::default()
                            })
                            .expect("save RoutineRun");
                        Some(rid)
                    } else {
                        None
                    };
                    let rule_policy = match rng.next_usize(4) {
                        0 => None,
                        1 => Some(PolicyDecision::Auto),
                        2 => Some(PolicyDecision::Confirm),
                        _ => Some(PolicyDecision::Deny),
                    };
                    let mut item = Inbox::note(format!("{marker} trust={trust:?}"), true, trust);
                    item.events = events;
                    item.run = run_id;
                    item.rule_policy = rule_policy;
                    h.engine.push_item(&h.bot.id, item);
                    expected_markers.push(marker);
                    trace.push(format!(
                        "step={step} push_item(trust={trust:?},ev={attach_ev},run={attach_run})"
                    ));
                }

                // 38..54: Arm FS-03 pre-resolve out-of-order race mode + enqueue & deliver!
                38..=53 => {
                    let race_mode = match rng.next_usize(5) {
                        0 => SendRaceMode::FastCompleteBeforeResolve {
                            terminal: rng.pick_terminal(),
                            high_context: rng.chance(1, 3),
                        },
                        1 => SendRaceMode::StaleIdleBeforeResolve,
                        2 => SendRaceMode::FastRestartBeforeResolve,
                        3 => SendRaceMode::DoubleFastTurnBeforeResolve,
                        _ => SendRaceMode::FastCompleteBeforeResolve {
                            terminal: TerminalStatus::Idle,
                            high_context: true,
                        },
                    };
                    h.backend.arm_send_mode(race_mode);
                    msg_seq += 1;
                    let marker = format!("[CHAOS_FS03 s={seed} seq={msg_seq}]");
                    let trust = rng.pick_trust();
                    h.engine.push_trusted(&h.bot.id, marker.clone(), true, trust);
                    expected_markers.push(marker);
                    h.engine.deliver(&h.bot.id).await;
                    trace.push(format!("step={step} fs03({race_mode:?},trust={trust:?})"));
                }

                // 54..64: Transient `session.send` RPC error interleaved with inbox enqueue & deliver.
                54..=63 => {
                    h.backend.arm_send_mode(SendRaceMode::TransientError);
                    msg_seq += 1;
                    let marker = format!("[CHAOS_ERR s={seed} seq={msg_seq}]");
                    h.engine
                        .push_trusted(&h.bot.id, marker.clone(), true, TurnTrust::Owner);
                    expected_markers.push(marker);
                    h.engine.deliver(&h.bot.id).await;
                    trace.push(format!("step={step} transient_send_error"));
                }

                // 64..76: Delayed `EV_SESSION_UPDATED(running)` -> `idle`/`error`/`exited` (possibly triggering compaction).
                64..=75 => {
                    let bot_sending = h.bot_is_sending();
                    let maybe_complete = {
                        let mut st = h.backend.state.lock().unwrap();
                        if st.in_flight_sends == 0
                            && st.in_flight_compacts == 0
                            && !bot_sending
                            && st.bot_status == "running"
                        {
                            let was_compacting = st.bot_compacting;
                            let term = if was_compacting {
                                TerminalStatus::Idle
                            } else {
                                rng.pick_terminal()
                            };
                            let ctx = if was_compacting {
                                15.0
                            } else if term == TerminalStatus::Idle && rng.chance(1, 3) {
                                85.0
                            } else {
                                22.0
                            };
                            if was_compacting {
                                st.bot_compacting = false;
                            }
                            if ctx >= compact_at as f64 && rng.chance(1, 4) {
                                st.compact_fail_next = true;
                            }
                            st.bot_status = term.as_str().into();
                            st.bot_context_pct = ctx;
                            Some((was_compacting, term, ctx))
                        } else {
                            None
                        }
                    };
                    if let Some((was_compacting, term, ctx)) = maybe_complete {
                        if was_compacting {
                            h.backend.publish_compact_event(&h.bot_sid, "done");
                        } else if rng.chance(1, 2) {
                            h.backend
                                .publish_bot_status(&h.bot_sid, &h.bot.id, "running", 30.0);
                        }
                        h.backend
                            .publish_bot_status(&h.bot_sid, &h.bot.id, term.as_str(), ctx);
                        trace.push(format!(
                            "step={step} delayed_complete(was_compact={was_compacting},term={term:?},ctx={ctx:.0})"
                        ));
                    } else {
                        tokio::task::yield_now().await;
                        trace.push(format!("step={step} delayed_complete(noop)"));
                    }
                }

                // 76..88: Bus lag storm (either genuine broadcast overflow dropping terminal/compact events,
                //         or direct back-to-back `on_bus_lagged()` bursts testing 0/1/2 coalescing).
                76..=87 => {
                    let drop_active_turn = rng.chance(1, 2);
                    if drop_active_turn {
                        let bot_sending = h.bot_is_sending();
                        let dropped = {
                            let mut st = h.backend.state.lock().unwrap();
                            if st.in_flight_sends == 0
                                && st.in_flight_compacts == 0
                                && !bot_sending
                                && (st.bot_status == "running" || st.bot_compacting)
                            {
                                let was_compacting = st.bot_compacting;
                                let term = if was_compacting {
                                    TerminalStatus::Idle
                                } else {
                                    rng.pick_terminal()
                                };
                                st.bot_compacting = false;
                                st.bot_status = term.as_str().into();
                                st.bot_context_pct = 15.0;
                                Some((was_compacting, term))
                            } else {
                                None
                            }
                        };
                        if let Some((was_compacting, term)) = dropped {
                            if was_compacting {
                                h.backend.publish_compact_event(&h.bot_sid, "done");
                            }
                            h.backend
                                .publish_bot_status(&h.bot_sid, &h.bot.id, term.as_str(), 15.0);
                            // Synchronously overflow the capacity-16 broadcast bus so the terminal
                            // event above is dropped and triggers genuine `RecvError::Lagged`.
                            h.backend.publish_lag_storm(&h.bot_sid, BUS_CAPACITY + 10);
                            trace.push(format!(
                                "step={step} lag_storm_drop(was_compact={was_compacting},term={term:?})"
                            ));
                        } else {
                            let burst = 2 + rng.next_usize(6);
                            for _ in 0..burst {
                                h.engine.on_bus_lagged();
                            }
                            trace.push(format!("step={step} on_bus_lagged_burst(n={burst})"));
                        }
                    } else {
                        let burst = 2 + rng.next_usize(7);
                        for _ in 0..burst {
                            h.engine.on_bus_lagged();
                        }
                        if rng.chance(1, 2) {
                            h.backend.publish_lag_storm(&h.bot_sid, BUS_CAPACITY + 8);
                        }
                        trace.push(format!("step={step} lag_burst(n={burst})"));
                    }
                }

                // 88..95: Concurrent `task_updated` / `turn_ended` racing with Bot inbox enqueue!
                88..=94 => {
                    let task_action = {
                        let mut st = h.backend.state.lock().unwrap();
                        if let Some(ts) = st.task_sessions.get_mut(&task_id) {
                            if ts.status == "running" {
                                let term = if rng.chance(1, 4) { "error" } else { "idle" };
                                ts.status = term.into();
                                ts.pending_question = false;
                                Some((term, false))
                            } else {
                                let ask_q = rng.chance(1, 5);
                                ts.status = "running".into();
                                ts.pending_question = ask_q;
                                Some(("running", ask_q))
                            }
                        } else {
                            None
                        }
                    };
                    if let Some((t_status, ask_q)) = task_action {
                        h.backend
                            .publish_task_status(&task_id, &task_sid, &h.bot.id, t_status, ask_q);
                    }
                    // Concurrently enqueue a Bot inbox message in the same step.
                    msg_seq += 1;
                    let marker = format!("[CHAOS_TASKRACE s={seed} seq={msg_seq}]");
                    h.engine
                        .push_trusted(&h.bot.id, marker.clone(), true, TurnTrust::TaskReport);
                    expected_markers.push(marker);
                    trace.push(format!("step={step} task_updated_race({task_action:?})"));
                }

                // 95..100: Concurrent multi-task `deliver()` + `on_bus_lagged()` contention burst.
                _ => {
                    let e1 = h.engine.clone();
                    let e2 = h.engine.clone();
                    let b1 = h.bot.id.clone();
                    let b2 = h.bot.id.clone();
                    let j1 = tokio::spawn(async move { e1.deliver(&b1).await });
                    let j2 = tokio::spawn(async move { e2.deliver(&b2).await });
                    h.engine.on_bus_lagged();
                    let _ = tokio::join!(j1, j2);
                    trace.push(format!("step={step} concurrent_deliver_and_lag"));
                }
            }

            if rng.chance(1, 2) {
                tokio::task::yield_now().await;
            }
        }

        h.settle_and_assert_invariants(
            seed,
            &mut rng,
            &expected_markers,
            &filtered_noise_markers,
            &trace,
        )
        .await;
        h.shutdown_clean().await;
    }
}

// ---------- Test 2: Focused FS-03 Out-of-Order `EV_SESSION_UPDATED` Regression Matrix ----------

#[tokio::test]
async fn chaos_fs03_out_of_order_session_updated_matrix() {
    let modes = [
        SendRaceMode::FastCompleteBeforeResolve {
            terminal: TerminalStatus::Idle,
            high_context: false,
        },
        SendRaceMode::FastCompleteBeforeResolve {
            terminal: TerminalStatus::Idle,
            high_context: true,
        },
        SendRaceMode::FastCompleteBeforeResolve {
            terminal: TerminalStatus::Error,
            high_context: false,
        },
        SendRaceMode::FastCompleteBeforeResolve {
            terminal: TerminalStatus::Exited,
            high_context: false,
        },
        SendRaceMode::StaleIdleBeforeResolve,
        SendRaceMode::FastRestartBeforeResolve,
        SendRaceMode::DoubleFastTurnBeforeResolve,
    ];

    for (idx, &mode) in modes.iter().enumerate() {
        let seed = 1000 + idx as u64;
        let mut rng = SplitMix64::new(seed);
        let h = ChaosHarness::new(seed, 70).await;
        let mut expected_markers = Vec::new();
        let mut trace = Vec::new();

        // Seed EventRow + RoutineRun tied to the first FS-03 turn.
        let ev_id = format!("ev_fs03_m_{idx}");
        let run_id = format!("run_fs03_m_{idx}");
        h.engine
            .store
            .add_event_with_inbox(
                &EventRow {
                    id: ev_id.clone(),
                    connector_id: "ext_chaos".into(),
                    bot_id: h.bot.id.clone(),
                    event_key: format!("k_fs03_m_{idx}"),
                    event_type: "im.message.created".into(),
                    text: format!("fs03 primary {idx}"),
                    at: now_ms(),
                    disposition: EventDisposition::Queued,
                    ..Default::default()
                },
                None,
                now_ms(),
            )
            .expect("seed fs03 event");
        h.engine
            .store
            .save_run(&RoutineRun {
                id: run_id.clone(),
                bot_id: h.bot.id.clone(),
                routine_id: "rt_fs03".into(),
                name: "FS03 Routine".into(),
                state: "queued".into(),
                started_at: now_ms(),
                ..Default::default()
            })
            .expect("save fs03 run");

        let m1 = format!("[FS03_PRIMARY idx={idx}]");
        let m2 = format!("[FS03_FOLLOWUP idx={idx}]");
        expected_markers.push(m1.clone());
        expected_markers.push(m2.clone());

        h.backend.set_resync_during_send(true);
        h.backend.set_seed_stream_on_send(true);
        h.backend.arm_send_mode(mode);
        // Also arm the same FS-03 mode on the second turn so BOTH trust tiers exercise the race.
        h.backend.arm_send_mode(mode);

        // Push primary (Owner, carrying EventRow + RoutineRun so Turn 1 deterministically hits `mode`)
        // and follow-up (External) so they execute across two sequential turns.
        let mut item1 = Inbox::note(m1, true, TurnTrust::Owner);
        item1.events = vec![ev_id.clone()];
        item1.run = Some(run_id.clone());
        h.engine.push_item(&h.bot.id, item1);
        h.engine
            .push_trusted(&h.bot.id, m2, true, TurnTrust::External);
        trace.push(format!("mode={mode:?}"));

        h.engine.deliver(&h.bot.id).await;

        // Immediately verify mode-specific post-Turn-1 state BEFORE yielding to Turn 2 or draining!
        let rt_after_t1 = h.snapshot_rt();
        assert!(
            !rt_after_t1.sending && rt_after_t1.send_phase == SendPhase::Idle,
            "FS-03 mode={mode:?}: deliver() must clear sending and SendPhase::Idle"
        );
        assert!(
            h.backend.in_flight_resync_races() >= 1,
            "FS-03 mode={mode:?}: in-flight resync_session_states race must run during Turn 1"
        );
        match mode {
            SendRaceMode::FastCompleteBeforeResolve {
                terminal,
                high_context,
            } => {
                assert_eq!(
                    rt_after_t1.status.as_deref(),
                    Some(terminal.as_str()),
                    "FS-03 mode={mode:?}: fast turn must preserve terminal status"
                );
                assert_eq!(
                    rt_after_t1.compacting,
                    terminal == TerminalStatus::Idle && high_context,
                    "FS-03 mode={mode:?}: compacting flag mismatch after fast turn"
                );
                assert!(rt_after_t1.turn_events.is_empty());
                assert!(rt_after_t1.turn_runs.is_empty());
                assert!(
                    h.engine.active_streams.lock().unwrap().is_empty()
                        && h.engine.session_to_bot.lock().unwrap().is_empty(),
                    "FS-03 mode={mode:?}: fast turn end must finalize seeded active stream"
                );
                let expected_disp = if terminal == TerminalStatus::Idle {
                    EventDisposition::Delivered
                } else {
                    EventDisposition::Queued
                };
                assert_eq!(
                    h.engine.store.event(&ev_id).expect("event").disposition,
                    expected_disp,
                    "FS-03 mode={mode:?}: unexpected EventDisposition after Turn 1"
                );
                assert_eq!(
                    h.engine.store.run(&run_id).expect("run").state,
                    "done",
                    "FS-03 mode={mode:?}: RoutineRun must reach done after fast turn"
                );
            }
            SendRaceMode::StaleIdleBeforeResolve => {
                assert_eq!(
                    rt_after_t1.status.as_deref(),
                    Some("running"),
                    "stale pre-send idle must NOT end active turn"
                );
                assert!(
                    !rt_after_t1.compacting,
                    "stale pre-send idle (ctx=95%) must NOT trigger compaction"
                );
                assert_eq!(
                    h.backend.compact_calls(),
                    0,
                    "stale pre-send idle must NOT invoke session.compact"
                );
                assert_eq!(
                    rt_after_t1.turn_events,
                    vec![ev_id.clone()],
                    "stale pre-send idle must keep active turn_events intact"
                );
                assert_eq!(
                    h.engine.store.event(&ev_id).expect("event").disposition,
                    EventDisposition::Queued
                );
                assert_eq!(h.engine.store.run(&run_id).expect("run").state, "running");
                assert!(
                    h.engine.active_streams.lock().unwrap().contains_key(&h.bot.id),
                    "active stream must remain live until StaleIdleBeforeResolve turn actually ends"
                );
            }
            SendRaceMode::FastRestartBeforeResolve => {
                assert_eq!(
                    rt_after_t1.status.as_deref(),
                    Some("running"),
                    "follow-up restart during send must preserve running status"
                );
                assert!(
                    !rt_after_t1.compacting,
                    "restarted follow-up turn (ctx=95%) must NOT trigger compaction"
                );
                assert_eq!(
                    h.backend.compact_calls(),
                    0,
                    "restarted follow-up turn must NOT invoke session.compact"
                );
                assert!(
                    rt_after_t1.turn_events.is_empty(),
                    "Turn 1 events must still be cleaned up on FastRestartBeforeResolve"
                );
                assert!(
                    h.engine.active_streams.lock().unwrap().is_empty()
                        && h.engine.session_to_bot.lock().unwrap().is_empty(),
                    "FastRestartBeforeResolve must finalize Turn 1 active stream"
                );
                assert_eq!(
                    h.engine.store.event(&ev_id).expect("event").disposition,
                    EventDisposition::Delivered
                );
                assert_eq!(h.engine.store.run(&run_id).expect("run").state, "done");
            }
            SendRaceMode::DoubleFastTurnBeforeResolve => {
                assert_eq!(
                    rt_after_t1.status.as_deref(),
                    Some("idle"),
                    "completed follow-up turn during send must settle to idle"
                );
                assert!(!rt_after_t1.compacting);
                assert_eq!(h.backend.compact_calls(), 0);
                assert!(rt_after_t1.turn_events.is_empty());
                assert!(
                    h.engine.active_streams.lock().unwrap().is_empty()
                        && h.engine.session_to_bot.lock().unwrap().is_empty(),
                    "DoubleFastTurnBeforeResolve must finalize Turn 1 active stream"
                );
                assert_eq!(
                    h.engine.store.event(&ev_id).expect("event").disposition,
                    EventDisposition::Delivered
                );
                assert_eq!(h.engine.store.run(&run_id).expect("run").state, "done");
            }
            SendRaceMode::NormalDelayed | SendRaceMode::TransientError => unreachable!(),
        }

        // Keep `draining == false` while settling Turn 1 so Turn 2 genuinely consumes the second armed `mode`.
        match mode {
            SendRaceMode::FastCompleteBeforeResolve {
                terminal: TerminalStatus::Idle,
                high_context: true,
            } => {
                // Wait for Turn 1's spawned `session.compact` to start, then finish compaction cleanly.
                let compact_deadline = Instant::now() + Duration::from_secs(2);
                let mut poll = 0usize;
                while Instant::now() < compact_deadline {
                    let started = {
                        let st = h.backend.state.lock().unwrap();
                        st.session_compact_calls >= 1 && st.bot_compacting && st.in_flight_compacts == 0
                    };
                    if started {
                        break;
                    }
                    poll += 1;
                    if poll <= 32 {
                        tokio::task::yield_now().await;
                    } else {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                }
                assert!(
                    h.backend.compact_calls() >= 1,
                    "high_context FastCompleteBeforeResolve must invoke session.compact"
                );
                {
                    let mut st = h.backend.state.lock().unwrap();
                    st.bot_compacting = false;
                    st.bot_context_pct = 15.0;
                    st.bot_status = "idle".into();
                }
                h.backend.publish_compact_event(&h.bot_sid, "done");
                h.backend
                    .publish_bot_status(&h.bot_sid, &h.bot.id, "idle", 15.0);
                trace.push("turn1_compaction_finished".into());
            }
            SendRaceMode::StaleIdleBeforeResolve | SendRaceMode::FastRestartBeforeResolve => {
                {
                    let mut st = h.backend.state.lock().unwrap();
                    st.bot_status = "idle".into();
                    st.bot_context_pct = 15.0;
                }
                h.backend
                    .publish_bot_status(&h.bot_sid, &h.bot.id, "idle", 15.0);
                trace.push("turn1_running_finished".into());
            }
            _ => {}
        }

        // Wait (with `draining == false`) until Turn 2 genuinely consumes the second armed `mode`.
        let t2_deadline = Instant::now() + Duration::from_secs(2);
        let mut t2_poll = 0usize;
        while Instant::now() < t2_deadline {
            let t2_done = h.backend.pending_send_modes_len() == 0
                && !h.bot_is_sending()
                && h.backend.state.lock().unwrap().in_flight_sends == 0;
            if t2_done {
                break;
            }
            t2_poll += 1;
            if t2_poll <= 32 {
                tokio::task::yield_now().await;
            } else {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }
        assert_eq!(
            h.backend.pending_send_modes_len(),
            0,
            "FS-03 mode={mode:?}: Turn 2 must consume the second armed mode before draining\n{}\n{}",
            h.rt_debug(),
            h.backend.snapshot_debug()
        );
        assert!(
            h.backend.in_flight_resync_races() >= 2,
            "FS-03 mode={mode:?}: both Turn 1 and Turn 2 must exercise in-flight resync race"
        );
        assert!(
            h.backend.seeded_streams() >= 2,
            "FS-03 mode={mode:?}: both Turn 1 and Turn 2 must exercise seeded active stream cleanup"
        );

        // Fire concurrent `on_bus_lagged()` after Turn 2 dispatch and verify full quiescence.
        h.engine.on_bus_lagged();
        h.engine.on_bus_lagged();
        trace.push("post_turn2_lag_pair".into());

        h.settle_and_assert_invariants(seed, &mut rng, &expected_markers, &[], &trace)
            .await;

        // Verify RoutineRun transitioned to terminal `done` (never left stuck in `queued`/`running`).
        let run_after = h.engine.store.run(&run_id).expect("load routine run");
        assert_eq!(
            run_after.state, "done",
            "FS-03 mode={mode:?}: routine run must reach done state"
        );
        // For turns that completed as `idle` (including StaleIdleBeforeResolve settled to idle above),
        // verify EventRow transitioned to Delivered.
        if matches!(
            mode,
            SendRaceMode::FastCompleteBeforeResolve {
                terminal: TerminalStatus::Idle,
                ..
            } | SendRaceMode::StaleIdleBeforeResolve
                | SendRaceMode::FastRestartBeforeResolve
                | SendRaceMode::DoubleFastTurnBeforeResolve
        ) {
            assert_eq!(
                h.engine.store.event(&ev_id).expect("event").disposition,
                EventDisposition::Delivered,
                "FS-03 mode={mode:?}: event should transition to Delivered"
            );
        }

        h.shutdown_clean().await;
    }
}

// ---------- Test 3: Coalesced `on_bus_lagged()` 0/1/2 State Machine & Compaction Lag Storms ----------

#[tokio::test]
async fn chaos_bus_lag_coalescing_state_machine_and_compaction_recovery() {
    // Part A: Deterministic 0 -> 1 -> 2 -> 1 -> 0 state-machine verification using a Semaphore gate.
    {
        let h = ChaosHarness::new(2001, 70).await;
        let (entered_tx, mut entered_rx) = mpsc::unbounded_channel::<usize>();
        let release = Arc::new(Semaphore::new(0));
        h.backend.state.lock().unwrap().slow_list_gate = Some(SlowListGate {
            entered_tx,
            release: release.clone(),
        });

        // Wedge Bot into running + compacting with a live stream and a queued message.
        let marker = "[COALESCED_RESYNC_RECOVERY]".to_string();
        h.seed_active_stream("ev_wedged_lag");
        assert!(
            h.engine.active_streams.lock().unwrap().contains_key(&h.bot.id),
            "active stream must be populated before on_bus_lagged"
        );
        assert_eq!(
            h.engine
                .session_to_bot
                .lock()
                .unwrap()
                .get(&h.bot_sid)
                .map(String::as_str),
            Some(h.bot.id.as_str()),
            "session_to_bot must be populated before on_bus_lagged"
        );
        {
            let mut bots = h.engine.bots.lock().unwrap();
            let rt = bots.entry(h.bot.id.clone()).or_default();
            rt.status = Some("running".into());
            rt.compacting = true;
            rt.turn_events = vec!["ev_wedged_lag".into()];
        }
        h.engine
            .push_trusted(&h.bot.id, marker.clone(), true, TurnTrust::Owner);

        // Daemon still reports `running` during Pass 1, then transitions to `idle` before Pass 2.
        {
            let mut st = h.backend.state.lock().unwrap();
            st.bot_status = "running".into();
            st.bot_compacting = true;
            st.bot_context_pct = 85.0;
        }

        assert_eq!(h.engine.resync_state.load(Ordering::Acquire), 0);

        // Call #1: IDLE(0) -> RUNNING(1), immediately aborts active stream, and enters Pass 1 `session.list`.
        h.engine.on_bus_lagged();
        assert!(
            h.engine.active_streams.lock().unwrap().is_empty(),
            "on_bus_lagged must abort and clear active_streams immediately"
        );
        assert!(
            h.engine.session_to_bot.lock().unwrap().is_empty(),
            "on_bus_lagged must clear session_to_bot immediately"
        );
        assert_eq!(h.engine.resync_state.load(Ordering::Acquire), 1);

        let pass1 = tokio::time::timeout(Duration::from_secs(2), entered_rx.recv())
            .await
            .expect("pass 1 timeout")
            .expect("pass 1 channel open");
        assert_eq!(pass1, 1);

        // Calls #2..=#11 while Pass 1 is in flight: RUNNING(1) -> DIRTY(2) and stays coalesced.
        for _ in 0..10 {
            h.engine.on_bus_lagged();
        }
        assert_eq!(h.engine.resync_state.load(Ordering::Acquire), 2);
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        assert!(
            entered_rx.try_recv().is_err(),
            "burst calls while Pass 1 is in flight must not spawn extra concurrent session.list calls"
        );

        // Release Pass 1 (which sees `running`), then transition daemon to compacted `idle` for Pass 2!
        release.add_permits(1);
        let pass2 = tokio::time::timeout(Duration::from_secs(2), entered_rx.recv())
            .await
            .expect("pass 2 timeout")
            .expect("pass 2 channel open");
        assert_eq!(pass2, 2);
        assert_eq!(
            h.engine.resync_state.load(Ordering::Acquire),
            1,
            "trailing pass must transition resync_state from DIRTY(2) back to RUNNING(1)"
        );

        // Daemon compaction finished behind the lag storm before Pass 2 builds its snapshot.
        {
            let mut st = h.backend.state.lock().unwrap();
            st.bot_compacting = false;
            st.bot_status = "idle".into();
            st.bot_context_pct = 15.0;
        }
        release.add_permits(1);

        // Wait for Pass 2 to return `resync_state` back to IDLE(0) (yield-first wall-clock deadline).
        let mut returned_idle = false;
        let idle_deadline = Instant::now() + Duration::from_secs(2);
        let mut poll_iter = 0usize;
        while Instant::now() < idle_deadline {
            if h.engine.resync_state.load(Ordering::Acquire) == 0 {
                returned_idle = true;
                break;
            }
            poll_iter += 1;
            if poll_iter <= 32 {
                tokio::task::yield_now().await;
            } else {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }
        assert!(returned_idle, "resync_state must return to 0 after Pass 2");
        assert!(
            entered_rx.try_recv().is_err(),
            "11 rapid on_bus_lagged calls must coalesce into exactly 2 session.list passes"
        );
        assert_eq!(h.backend.list_calls(), 2);

        // Remove gate so settle can finish the newly dispatched turn cleanly.
        h.backend.state.lock().unwrap().slow_list_gate = None;
        let mut rng = SplitMix64::new(2001);
        h.settle_and_assert_invariants(
            2001,
            &mut rng,
            &[marker],
            &[],
            &["coalesced_0_1_2_1_0_pass".into()],
        )
        .await;
        h.shutdown_clean().await;
    }

    // Part B: Seeded compaction (`CompactStart` / `CompactEnd`) interrupted by lag storms & transient compact errors.
    for seed in 2010..=2019 {
        let mut rng = SplitMix64::new(seed);
        let h = ChaosHarness::new(seed, 60).await;
        let mut expected = Vec::new();
        let mut trace = Vec::new();

        for round in 0..4 {
            let m_first = format!("[COMPACT_PRE s={seed} r={round}]");
            let m_queued = format!("[COMPACT_POST s={seed} r={round}]");
            expected.push(m_first.clone());
            expected.push(m_queued.clone());

            // Arm fast high-context idle for `m_first` (triggers `session.compact`), and fast low-context
            // idle for `m_queued` so each round drains back to idle before the next round starts.
            h.backend
                .arm_send_mode(SendRaceMode::FastCompleteBeforeResolve {
                    terminal: TerminalStatus::Idle,
                    high_context: true,
                });
            h.backend
                .arm_send_mode(SendRaceMode::FastCompleteBeforeResolve {
                    terminal: TerminalStatus::Idle,
                    high_context: false,
                });
            // Keep round 0 compaction succeeding with a genuine lag drop so every seed verifies both
            // compaction recovery and `RecvError::Lagged`; randomize transient compact errors on rounds 1..4.
            let fail_compact = round > 0 && rng.chance(1, 3);
            if fail_compact {
                h.backend.set_compact_fail_next(true);
            }
            let compacts_before = h.backend.compact_calls();
            h.engine
                .push_trusted(&h.bot.id, m_first, true, TurnTrust::Owner);
            h.engine.deliver(&h.bot.id).await;

            // Wait until `spawn_post_turn_followup` has invoked `session.compact` and it either entered
            // daemon compaction or failed and rolled back `rt.compacting`.
            let compact_deadline = Instant::now() + Duration::from_secs(2);
            let mut cpoll = 0usize;
            while Instant::now() < compact_deadline {
                let ready = {
                    let st = h.backend.state.lock().unwrap();
                    st.session_compact_calls > compacts_before && st.in_flight_compacts == 0
                };
                if ready {
                    break;
                }
                cpoll += 1;
                if cpoll <= 32 {
                    tokio::task::yield_now().await;
                } else {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            }
            assert!(
                h.backend.compact_calls() > compacts_before,
                "seed={seed} round={round}: high-context turn must invoke session.compact"
            );

            // Enqueue follow-up message while compacting (or right after transient compact failure rollback).
            h.engine
                .push_trusted(&h.bot.id, m_queued, true, TurnTrust::External);

            // Interrupt compaction with `CompactEnd` + `idle`; drop behind a genuine lag storm on
            // round 0 and ~50% of subsequent rounds.
            let drop_compact_end = round == 0 || rng.chance(1, 2);
            let compacting_now = {
                let mut st = h.backend.state.lock().unwrap();
                if st.bot_compacting && st.in_flight_compacts == 0 {
                    st.bot_compacting = false;
                    st.bot_status = "idle".into();
                    st.bot_context_pct = 15.0;
                    true
                } else {
                    false
                }
            };
            if compacting_now {
                h.backend.publish_compact_event(&h.bot_sid, "done");
                h.backend
                    .publish_bot_status(&h.bot_sid, &h.bot.id, "idle", 15.0);
                if drop_compact_end {
                    h.backend.publish_lag_storm(&h.bot_sid, BUS_CAPACITY + 12);
                }
            } else {
                // Transient compact failure already rolled `rt.compacting` back to false; dispatch `m_queued`
                // directly so low-context completion clears `contextPercent` before trailing lag bursts.
                h.engine.deliver(&h.bot.id).await;
            }
            for _ in 0..(2 + rng.next_usize(5)) {
                h.engine.on_bus_lagged();
            }
            trace.push(format!(
                "round={round} fail_compact={fail_compact} compacting={compacting_now} drop_end={drop_compact_end}"
            ));

            // Wait for this round to finish `m_queued` and return to idle so Rounds 1..3 execute live.
            let round_deadline = Instant::now() + Duration::from_secs(2);
            let mut rpoll = 0usize;
            let mut stable = 0usize;
            while Instant::now() < round_deadline {
                if h.is_engine_quiescent() && h.backend.pending_send_modes_len() == 0 {
                    stable += 1;
                    if stable >= 2 {
                        break;
                    }
                } else {
                    stable = 0;
                }
                rpoll += 1;
                if rpoll <= 32 {
                    tokio::task::yield_now().await;
                } else {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            }
            assert_eq!(
                h.backend.pending_send_modes_len(),
                0,
                "seed={seed} round={round}: both m_first and m_queued must execute in-round\n{}\n{}",
                h.rt_debug(),
                h.backend.snapshot_debug()
            );
        }

        assert!(
            h.backend.compact_calls() >= 4,
            "seed={seed}: expected >= 4 session.compact calls across 4 rounds, got {}",
            h.backend.compact_calls()
        );
        assert!(
            h.backend.bus_lag_count.load(Ordering::Acquire) > 0,
            "seed={seed}: expected genuine RecvError::Lagged during compaction lag storms"
        );

        h.settle_and_assert_invariants(seed, &mut rng, &expected, &[], &trace)
            .await;
        h.shutdown_clean().await;
    }
}

// ---------- Test 4: Concurrent `task_updated` / `turn_ended` + Transient `session.send` Errors ----------

#[tokio::test]
async fn chaos_concurrent_task_turn_ended_and_transient_send_errors() {
    for seed in 3001..=3015 {
        let mut rng = SplitMix64::new(seed);
        let h = ChaosHarness::new(seed, 70).await;
        let t1 = format!("task_a_s{seed}");
        let t2 = format!("task_b_s{seed}");
        let ts1 = format!("sess_ta_s{seed}");
        let ts2 = format!("sess_tb_s{seed}");
        h.spawn_active_task(&t1, &ts1, "Background Task A");
        h.spawn_active_task(&t2, &ts2, "Background Task B");
        h.backend.set_seed_stream_on_send(true);

        let mut expected = Vec::new();
        let mut trace = Vec::new();

        for step in 0..24 {
            // Interleave transient `session.send` errors (~30% of sends) with successes.
            if rng.chance(3, 10) {
                h.backend.arm_send_mode(SendRaceMode::TransientError);
            } else if rng.chance(1, 3) {
                h.backend
                    .arm_send_mode(SendRaceMode::FastCompleteBeforeResolve {
                        terminal: rng.pick_terminal(),
                        high_context: false,
                    });
            }

            // Drive one of the two tasks through running -> idle/error (triggering `turn_ended`)
            // concurrently with Bot inbox arrivals!
            let (tid, tsid) = if rng.chance(1, 2) {
                (&t1, &ts1)
            } else {
                (&t2, &ts2)
            };
            let next_task_state = {
                let mut st = h.backend.state.lock().unwrap();
                let ts = st.task_sessions.get_mut(tid).expect("task registered");
                if ts.status == "running" {
                    let term = if rng.chance(1, 4) { "error" } else { "idle" };
                    ts.status = term.into();
                    ts.pending_question = false;
                    (term, false)
                } else {
                    ts.status = "running".into();
                    ts.pending_question = false;
                    ("running", false)
                }
            };
            h.backend
                .publish_task_status(tid, tsid, &h.bot.id, next_task_state.0, next_task_state.1);

            let marker = format!("[TASK_ERR_MIX s={seed} step={step}]");
            if rng.chance(1, 2) {
                let ev = make_inbox_event(
                    seed,
                    step + 1,
                    &h.bot.id,
                    "dm",
                    "u_owner",
                    "owner",
                    true,
                    marker.clone(),
                );
                let res = h.engine.ycp_inbox_push("ext_chaos", vec![ev]).await;
                assert_eq!(res[0].status, "accepted");
            } else {
                h.engine
                    .push_trusted(&h.bot.id, marker.clone(), true, rng.pick_trust());
            }
            expected.push(marker);

            if rng.chance(1, 4) {
                h.engine.on_bus_lagged();
            }

            // Occasionally settle an active Bot turn mid-loop so multiple turns run during chaos.
            let bot_sending = h.bot_is_sending();
            let settled_mid = {
                let mut st = h.backend.state.lock().unwrap();
                if st.in_flight_sends == 0 && !bot_sending && st.bot_status == "running" && rng.chance(1, 2) {
                    let term = rng.pick_terminal();
                    st.bot_status = term.as_str().into();
                    st.bot_context_pct = 20.0;
                    Some(term)
                } else {
                    None
                }
            };
            if let Some(term) = settled_mid {
                h.backend
                    .publish_bot_status(&h.bot_sid, &h.bot.id, term.as_str(), 20.0);
            }

            trace.push(format!("step={step} task={tid}->{}", next_task_state.0));
            tokio::task::yield_now().await;
        }

        h.settle_and_assert_invariants(seed, &mut rng, &expected, &[], &trace)
            .await;
        assert!(
            h.backend.seeded_streams() > 0,
            "seed={seed}: expected live streams to be seeded and drained during transient/task chaos"
        );
        h.shutdown_clean().await;
    }
}
