//! Generic short-lived agent process probe, ACP probe state machine, and multi-account quota cache/orchestration.
//! Contains zero concrete AI agent branches; agent-specific probes live in `agents/<name>/probe.rs`.

use crate::adapters::JsonProc;
use crate::hub::Hub;
use crate::util::now_ms;
use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::Semaphore;
use yi_proto::*;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct QuotaWindow {
    pub(crate) label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) label_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) label_params: Option<serde_json::Map<String, Value>>,
    pub(crate) used_percent: Value,
    pub(crate) resets_at: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) detail_i18n: Option<ErrorDetail>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct QuotaInfo {
    pub(crate) account: Value,
    pub(crate) windows: Vec<QuotaWindow>,
    pub(crate) note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) note_detail: Option<ErrorDetail>,
}

impl QuotaInfo {
    pub(crate) fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or_else(|_| json!({}))
    }
}

pub(crate) fn err_detail(e: &anyhow::Error) -> Option<ErrorDetail> {
    e.chain()
        .find_map(|c| c.downcast_ref::<AppError>())
        .and_then(|a| a.detail.clone())
}

pub(crate) fn label_params_map(pairs: &[(&str, Value)]) -> Option<serde_json::Map<String, Value>> {
    if pairs.is_empty() {
        return None;
    }
    let mut m = serde_json::Map::new();
    for (k, v) in pairs {
        m.insert((*k).to_string(), v.clone());
    }
    Some(m)
}

pub(crate) fn window_label(
    mins: u64,
) -> (String, &'static str, Option<serde_json::Map<String, Value>>) {
    match mins {
        300 => ("5-hour".into(), "quota.fiveHour", None),
        10080 => ("Weekly".into(), "quota.weekly", None),
        m if m % 1440 == 0 => {
            let count = m / 1440;
            (
                format!("{count}-day"),
                "quota.days",
                label_params_map(&[("count", json!(count))]),
            )
        }
        m if m % 60 == 0 => {
            let count = m / 60;
            (
                format!("{count}-hour"),
                "quota.hours",
                label_params_map(&[("count", json!(count))]),
            )
        }
        m => (
            format!("{m}-min"),
            "quota.minutes",
            label_params_map(&[("count", json!(m))]),
        ),
    }
}

pub(crate) fn fmt_num(x: f64) -> String {
    if x.fract() == 0.0 {
        format!("{x:.0}")
    } else {
        format!("{x:.2}")
    }
}

pub(crate) fn json_epoch_ms(v: &Value) -> Value {
    let ms = v.as_i64().or_else(|| v.as_f64().map(|f| f as i64));
    match ms {
        Some(n) if n > 0 => json!(n),
        _ => Value::Null,
    }
}

pub(crate) fn round_pct(v: f64) -> f64 {
    (v.clamp(0.0, 100.0) * 10.0).round() / 10.0
}

pub(crate) fn rpc_error_message(v: &Value) -> Option<String> {
    fn non_empty(field: &Value) -> Option<&str> {
        field.as_str().map(str::trim).filter(|s| !s.is_empty())
    }
    let e = v.get("error")?;
    non_empty(&e["data"]["details"])
        .or_else(|| non_empty(&e["data"]["message"]))
        .or_else(|| non_empty(&e["data"]))
        .or_else(|| non_empty(&e["message"]))
        .map(str::to_string)
        .or_else(|| Some(e.to_string()))
}

pub(crate) fn tool_not_found_err(agent_id: &str) -> anyhow::Error {
    AppError::coded(
        error_codes::NOT_FOUND,
        "quota.toolNotFound",
        format!("{agent_id} was not found on this machine"),
    )
    .param("tool", agent_id)
    .param("agent", agent_id)
    .into()
}

pub(crate) const TIMEOUT: Duration = Duration::from_secs(30);
/// Model catalog probes allow longer cold-start handshakes (some ACP CLIs take 30 s+ for `session/new`).
pub(crate) const MODELS_TIMEOUT: Duration = Duration::from_secs(90);
/// Overall wall-clock budget for one model refresh call (the client waits 120 s for `agents.models` / `session.models`).
pub const MODELS_BUDGET: Duration = Duration::from_secs(100);
/// How long quota results are cached to avoid spawning probe processes on every view switch.
const QUOTA_TTL_MS: i64 = 60_000;

static QUOTA_CACHE: Mutex<Option<HashMap<String, (i64, Value)>>> = Mutex::new(None);

#[derive(Clone)]
struct QuotaFlightErr {
    message: String,
    app: Option<AppError>,
}

impl QuotaFlightErr {
    fn from_anyhow(e: anyhow::Error) -> Self {
        let app = e.chain().find_map(|c| c.downcast_ref::<AppError>()).cloned();
        Self {
            message: e.to_string(),
            app,
        }
    }

    fn into_anyhow(self) -> anyhow::Error {
        match self.app {
            Some(app) => app.into(),
            None => anyhow!("{}", self.message),
        }
    }
}

type QuotaFlightRx =
    tokio::sync::watch::Receiver<Option<std::result::Result<Value, QuotaFlightErr>>>;

#[derive(Default)]
struct QuotaFlights {
    map: Mutex<HashMap<String, QuotaFlightRx>>,
}

struct QuotaFlightGuard {
    flights: Arc<QuotaFlights>,
    key: String,
}

impl Drop for QuotaFlightGuard {
    fn drop(&mut self) {
        self.flights.map.lock().unwrap().remove(&self.key);
    }
}

impl QuotaFlights {
    /// Deduplicate concurrent in-flight probes for the same key.
    /// Runs `work` in a spawned task so cancelling one caller does not abort other waiters.
    async fn run<F, Fut>(self: &Arc<Self>, key: String, work: F) -> Result<Value>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<Value>> + Send + 'static,
    {
        let mut rx = {
            let mut map = self.map.lock().unwrap();
            if let Some(existing) = map.get(&key) {
                existing.clone()
            } else {
                let (tx, rx) = tokio::sync::watch::channel(None);
                map.insert(key.clone(), rx.clone());
                let guard = QuotaFlightGuard {
                    flights: Arc::clone(self),
                    key,
                };
                drop(map);
                let fut = work();
                tokio::spawn(async move {
                    let guard = guard;
                    let res = fut.await.map_err(QuotaFlightErr::from_anyhow);
                    drop(guard);
                    let _ = tx.send(Some(res));
                });
                rx
            }
        };
        loop {
            if let Some(res) = rx.borrow_and_update().clone() {
                return res.map_err(QuotaFlightErr::into_anyhow);
            }
            if rx.changed().await.is_err() {
                if let Some(res) = rx.borrow_and_update().clone() {
                    return res.map_err(QuotaFlightErr::into_anyhow);
                }
                bail!(AppError::i18n(
                    "quota.probeInterrupted",
                    "Quota probe was interrupted",
                ));
            }
        }
    }
}

static QUOTA_INFLIGHT: OnceLock<Arc<QuotaFlights>> = OnceLock::new();

fn quota_flights() -> &'static Arc<QuotaFlights> {
    QUOTA_INFLIGHT.get_or_init(|| Arc::new(QuotaFlights::default()))
}

pub(crate) enum Step {
    Send(Vec<Value>),
    Wait,
    /// Keep reading notifications briefly (e.g. post-`session/new` `available_commands_update`),
    /// completing cleanly as `Ok(())` when the drain deadline elapses or the process exits.
    Drain(Duration),
    Done,
}

pub(crate) fn probe_dir() -> PathBuf {
    let d = crate::paths::base_dir().join("probe");
    let _ = std::fs::create_dir_all(&d);
    d
}

#[derive(Clone, Default)]
pub(crate) struct ProbeEnv {
    pub(crate) env: BTreeMap<String, String>,
    pub(crate) env_unset: Vec<String>,
    pub(crate) auth_kind: Option<AccountAuthKind>,
    pub(crate) auth_method: Option<String>,
    pub(crate) identity: AccountIdentity,
    pub(crate) account_id: Option<String>,
    pub(crate) account_label: Option<String>,
    /// Optional driver-supplied fallback credential bytes when probing an OAuth snapshot without touching live host files.
    pub(crate) fallback_auth_bytes: Option<Vec<u8>>,
}

impl ProbeEnv {
    pub(crate) fn from_resolved(res: &crate::accounts::ResolvedAccount) -> Self {
        Self {
            env: res.env.clone(),
            env_unset: res.env_unset.clone(),
            auth_kind: Some(res.auth_kind),
            auth_method: res.auth_method.clone(),
            identity: res.identity.clone(),
            account_id: Some(res.id.clone()),
            account_label: Some(res.label.clone()),
            fallback_auth_bytes: None,
        }
    }
}

/// Start a short-lived JSON-line process, send initial messages, and feed stdout JSON objects to `on` until `Step::Done` or timeout.
pub(crate) async fn converse(
    agent_id: &str,
    program: &Path,
    args: &[&str],
    first: Vec<Value>,
    on: impl FnMut(&Value) -> Step,
) -> Result<()> {
    converse_in_env(
        agent_id,
        program,
        &ProbeEnv::default(),
        args,
        &probe_dir(),
        TIMEOUT,
        first,
        on,
    )
    .await
}

pub(crate) async fn converse_env(
    agent_id: &str,
    program: &Path,
    penv: &ProbeEnv,
    args: &[&str],
    first: Vec<Value>,
    on: impl FnMut(&Value) -> Step,
) -> Result<()> {
    converse_in_env(
        agent_id,
        program,
        penv,
        args,
        &probe_dir(),
        TIMEOUT,
        first,
        on,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn converse_in_env(
    agent_id: &str,
    program: &Path,
    penv: &ProbeEnv,
    args: &[&str],
    cwd: &Path,
    timeout: Duration,
    first: Vec<Value>,
    mut on: impl FnMut(&Value) -> Step,
) -> Result<()> {
    converse_in_env_with_drain(agent_id, program, penv, args, cwd, timeout, first, |ev| match ev {
        Some(v) => on(v),
        None => Step::Done,
    })
    .await
}

#[allow(clippy::too_many_arguments)]
async fn converse_in_env_with_drain(
    agent_id: &str,
    program: &Path,
    penv: &ProbeEnv,
    args: &[&str],
    cwd: &Path,
    timeout: Duration,
    first: Vec<Value>,
    mut on: impl FnMut(Option<&Value>) -> Step,
) -> Result<()> {
    let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    let mut p = JsonProc::spawn_with_env(program, &args, cwd, &penv.env, &penv.env_unset)?;
    for m in first {
        p.send(&m).await?;
    }
    let r = tokio::time::timeout(timeout, async {
        let mut drain_deadline: Option<tokio::time::Instant> = None;
        loop {
            let step = if let Some(dl) = drain_deadline {
                match tokio::time::timeout_at(dl, p.stdout.next_line()).await {
                    Ok(Ok(Some(line))) => {
                        let Ok(v) = serde_json::from_str::<Value>(&line) else {
                            continue;
                        };
                        on(Some(&v))
                    }
                    Ok(Ok(None)) | Ok(Err(_)) => return Ok(()),
                    Err(_) => {
                        drain_deadline = None;
                        on(None)
                    }
                }
            } else {
                match p.stdout.next_line().await {
                    Ok(Some(line)) => {
                        let Ok(v) = serde_json::from_str::<Value>(&line) else {
                            continue;
                        };
                        on(Some(&v))
                    }
                    Ok(None) | Err(_) => {
                        bail!(AppError::i18n(
                            "quota.toolExitedUnexpectedly",
                            format!("{agent_id} exited unexpectedly"),
                        )
                        .param("tool", agent_id)
                        .param("agent", agent_id));
                    }
                }
            };
            match step {
                Step::Send(ms) => {
                    drain_deadline = None;
                    for m in ms {
                        p.send(&m).await?;
                    }
                }
                Step::Wait => {}
                Step::Drain(d) => {
                    drain_deadline.get_or_insert_with(|| tokio::time::Instant::now() + d);
                }
                Step::Done => return Ok(()),
            }
        }
    })
    .await;
    let _ = p.finish(true).await;
    match r {
        Ok(r) => r,
        Err(_) => bail!(AppError::timeout(
            "quota.probeTimeout",
            format!("Timed out querying {agent_id}"),
        )
        .param("tool", agent_id)
        .param("agent", agent_id)),
    }
}

/// Outcome of probing an agent's model catalog.
/// `authoritative_efforts` records the exact subset of model ids whose effort options were observed
/// during a partial sweep so unswept models keep their cached efforts. `None` means every model is complete.
#[derive(Debug, Default)]
pub struct ModelsProbe {
    pub models: Vec<ModelOption>,
    pub authoritative_efforts: Option<HashSet<String>>,
}

impl ModelsProbe {
    /// Whether every returned model's effort list was authoritatively inspected by this probe.
    pub fn efforts_complete(&self) -> bool {
        match &self.authoritative_efforts {
            None => true,
            Some(inspected) => {
                !self.models.is_empty() && self.models.iter().all(|m| inspected.contains(&m.id))
            }
        }
    }
}

/// Raw result returned by a single-agent model or quota probe.
#[derive(Default)]
pub(crate) struct Probe {
    pub(crate) models: Vec<ModelOption>,
    pub(crate) authoritative_efforts: Option<HashSet<String>>,
    pub(crate) commands: Vec<SlashCommand>,
    pub(crate) quota: Option<Value>,
}

/// Next step requested by an `AcpProbeDialect`.
pub(crate) enum AcpProbeStep {
    Send(Vec<Value>),
    /// Trigger a `session/new` (`id: 2`) handshake and record its `sessionId`.
    RequestNewSession,
    Wait,
    /// Clean up the temporary session via `delete_session_method()` if one was created, otherwise finish.
    Finish,
    #[allow(dead_code)]
    Done,
}

/// Agent-specific hooks for the shared ACP JSON-RPC probe state machine.
pub(crate) trait AcpProbeDialect {
    /// Inspect the `initialize` (`id: 1`) result.
    fn on_initialize(&mut self, _result: &Value) {}

    /// Optional step right after `initialize` / `authenticate` instead of `session/new`.
    fn after_auth(&mut self) -> Option<AcpProbeStep> {
        None
    }

    /// Parse models from a `session/new` (`id: 2`) result.
    fn parse_models(&mut self, result: &Value) -> Vec<ModelOption> {
        crate::adapters::acp::parse_models(result)
    }

    /// Whether a `session/new` JSON-RPC error should be recorded as a probe failure.
    fn record_session_new_error(&self) -> bool {
        false
    }

    /// Invoked after `session/new` succeeds and `out.models` / `sid` are populated.
    fn on_session_ready(&mut self, _sid: &str, _result: &Value, _out: &mut Probe) -> AcpProbeStep {
        AcpProbeStep::Finish
    }

    /// Handle any custom JSON-RPC response (`id` other than 1, 2, 4, 99).
    fn on_custom_response(
        &mut self,
        _id: u64,
        _sid: &str,
        _msg: &Value,
        _out: &mut Probe,
        _error: &mut Option<String>,
    ) -> AcpProbeStep {
        AcpProbeStep::Wait
    }

    /// Optionally classify an `available_commands_update` entry as a skill from its untruncated description.
    fn classify_skill_command(&self, _raw_desc: &str) -> Option<&'static str> {
        None
    }

    /// Optionally classify an `available_commands_update` entry as a skill from the full raw
    /// command object (including `_meta`) and probe working directory. Defaults to delegating
    /// to [`Self::classify_skill_command`] with the raw untruncated description.
    fn classify_command_skill(&self, cmd: &Value, _cwd: &Path) -> Option<&'static str> {
        self.classify_skill_command(cmd["description"].as_str().unwrap_or(""))
    }

    /// Inspect any JSON-RPC notification received during probing (e.g. custom command announcements).
    fn on_notification(&mut self, _method: &str, _params: &Value, _out: &mut Probe) {}

    /// RPC method name used to delete the temporary probe session on finish (e.g. `"session/delete"`).
    fn delete_session_method(&self) -> Option<&'static str> {
        None
    }

    /// Whether to wait briefly for asynchronous command notifications before deleting/closing the probe session.
    /// Quota-only probes may return `false` to avoid extra latency when commands are not persisted.
    fn drain_commands_on_finish(&self) -> bool {
        true
    }
}

/// Default ACP probe dialect (standard model parsing + optional `session/delete` cleanup).
#[derive(Default)]
pub(crate) struct DefaultAcpProbe {
    pub(crate) delete_method: Option<&'static str>,
}

impl AcpProbeDialect for DefaultAcpProbe {
    fn delete_session_method(&self) -> Option<&'static str> {
        self.delete_method
    }
}

/// Brief post-handshake drain window for ACP CLIs that push `available_commands_update`
/// asynchronously right after returning the `session/new` response.
pub(crate) const ACP_COMMANDS_DRAIN: Duration = Duration::from_millis(350);

#[derive(Clone, Copy, PartialEq, Eq)]
enum DrainMode {
    None,
    /// Waiting briefly for late command notifications before finishing (`delete_session_method == None`).
    BeforeDone,
    /// Waiting briefly for late command notifications before sending `delete_session_method` (`id = 4`).
    BeforeDelete,
}

pub(crate) struct AcpProbe<D: AcpProbeDialect> {
    cwd: String,
    explicit_auth: Option<String>,
    sid: String,
    drain: DrainMode,
    pub(crate) dialect: D,
    pub(crate) out: Probe,
    pub(crate) error: Option<String>,
}

impl<D: AcpProbeDialect> AcpProbe<D> {
    pub(crate) fn new(cwd: String, explicit_auth: Option<String>, dialect: D) -> Self {
        Self {
            cwd,
            explicit_auth,
            sid: String::new(),
            drain: DrainMode::None,
            dialect,
            out: Probe::default(),
            error: None,
        }
    }

    fn send_session_new(&self) -> Step {
        Step::Send(vec![json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/new",
            "params": {"cwd": self.cwd, "mcpServers": []}
        })])
    }

    fn delete_session_step(&self) -> Step {
        match self.dialect.delete_session_method() {
            Some(method) if !self.sid.is_empty() => Step::Send(vec![json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": method,
                "params": {"sessionId": self.sid}
            })]),
            _ => Step::Done,
        }
    }

    fn finish_or_delete(&mut self) -> Step {
        if self.sid.is_empty() {
            return Step::Done;
        }
        if self.error.is_none()
            && self.out.commands.is_empty()
            && self.dialect.drain_commands_on_finish()
        {
            self.drain = if self.dialect.delete_session_method().is_some() {
                DrainMode::BeforeDelete
            } else {
                DrainMode::BeforeDone
            };
            return Step::Drain(ACP_COMMANDS_DRAIN);
        }
        self.delete_session_step()
    }

    pub(crate) fn on_drain_elapsed(&mut self) -> Step {
        match std::mem::replace(&mut self.drain, DrainMode::None) {
            DrainMode::BeforeDelete => self.delete_session_step(),
            DrainMode::BeforeDone | DrainMode::None => Step::Done,
        }
    }

    fn resolve_step(&mut self, step: AcpProbeStep) -> Step {
        match step {
            AcpProbeStep::Send(ms) => Step::Send(ms),
            AcpProbeStep::RequestNewSession => self.send_session_new(),
            AcpProbeStep::Wait => Step::Wait,
            AcpProbeStep::Finish => self.finish_or_delete(),
            AcpProbeStep::Done => Step::Done,
        }
    }

    fn next_after_auth(&mut self) -> Step {
        match self.dialect.after_auth() {
            Some(step) => self.resolve_step(step),
            None => self.send_session_new(),
        }
    }

    pub(crate) fn on_message(&mut self, v: &Value) -> Step {
        if let Some(method) = v["method"].as_str() {
            if method == "session/update" {
                let u = &v["params"]["update"];
                if u["sessionUpdate"].as_str() == Some("available_commands_update") {
                    let parsed = crate::adapters::acp::parse_available_commands(u, |cmd| {
                        self.dialect
                            .classify_command_skill(cmd, Path::new(&self.cwd))
                    });
                    if !parsed.is_empty() {
                        self.out.commands = parsed;
                    }
                }
            }
            self.dialect.on_notification(method, &v["params"], &mut self.out);
            if self.drain != DrainMode::None && !self.out.commands.is_empty() {
                return self.on_drain_elapsed();
            }
            return Step::Wait;
        }
        let Some(id) = v["id"].as_u64() else {
            return Step::Wait;
        };
        let r = &v["result"];
        match id {
            1 => {
                if let Some(err) = rpc_error_message(v) {
                    self.error = Some(err);
                    return Step::Done;
                }
                self.dialect.on_initialize(r);
                if let Some(m) = self.explicit_auth.as_deref() {
                    Step::Send(vec![json!({
                        "jsonrpc": "2.0",
                        "id": 99,
                        "method": "authenticate",
                        "params": {"methodId": m}
                    })])
                } else {
                    self.next_after_auth()
                }
            }
            99 => self.next_after_auth(),
            2 => {
                if let Some(err) = rpc_error_message(v) {
                    if self.dialect.record_session_new_error() {
                        self.error = Some(err);
                    }
                    return Step::Done;
                }
                self.out.models = self.dialect.parse_models(r);
                self.sid = r["sessionId"].as_str().unwrap_or("").to_string();
                let step = self.dialect.on_session_ready(&self.sid, r, &mut self.out);
                self.resolve_step(step)
            }
            4 => {
                self.drain = DrainMode::None;
                Step::Done
            }
            _ => {
                let step =
                    self.dialect
                        .on_custom_response(id, &self.sid, v, &mut self.out, &mut self.error);
                self.resolve_step(step)
            }
        }
    }
}

/// Run an ephemeral ACP probe process parameterized by `dialect`.
pub(crate) async fn run_acp_probe<D: AcpProbeDialect>(
    agent_id: &str,
    program: &Path,
    acp_arg: &str,
    client_caps: Value,
    penv: &ProbeEnv,
    timeout: Duration,
    dialect: D,
) -> Result<Probe> {
    run_acp_probe_args(agent_id, program, &[acp_arg], client_caps, penv, timeout, dialect).await
}

/// Run an ephemeral ACP probe process with custom multi-argument CLI flags.
pub(crate) async fn run_acp_probe_args<D: AcpProbeDialect>(
    agent_id: &str,
    program: &Path,
    args: &[&str],
    client_caps: Value,
    penv: &ProbeEnv,
    timeout: Duration,
    dialect: D,
) -> Result<Probe> {
    let dir = probe_dir();
    let cwd = dir.display().to_string();
    let init = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": 1,
            "clientCapabilities": client_caps,
            "clientInfo": {"name": "yi-console", "version": DAEMON_VERSION}
        }
    });
    let mut state = AcpProbe::new(cwd, penv.auth_method.clone(), dialect);
    converse_in_env_with_drain(
        agent_id,
        program,
        penv,
        args,
        &dir,
        timeout,
        vec![init],
        |ev| match ev {
            Some(v) => state.on_message(v),
            None => state.on_drain_elapsed(),
        },
    )
    .await?;
    if let Some(err) = state.error {
        bail!("{err}");
    }
    Ok(state.out)
}

/// Shared HTTP `/models` endpoint check for API key profiles returning how many models the endpoint lists.
pub(crate) fn fetch_models_count(url: &str, headers: &[(&str, &str)]) -> Result<usize> {
    let mut req = ureq::get(url);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let resp = req
        .config()
        .timeout_global(Some(Duration::from_secs(15)))
        .build()
        .call();
    let mut resp = match resp {
        Ok(r) => r,
        Err(ureq::Error::StatusCode(401 | 403)) => bail!(AppError::unauthorized(
            "account.apiKeyInvalidOrForbidden",
            "Invalid API key or insufficient permissions (HTTP 401/403)",
        )),
        Err(ureq::Error::StatusCode(404)) => bail!(AppError::coded(
            error_codes::NOT_FOUND,
            "account.apiEndpointNotFound",
            "Invalid endpoint URL: models endpoint not found (HTTP 404)",
        )),
        Err(ureq::Error::StatusCode(code)) => bail!(AppError::i18n(
            "account.apiHttpError",
            format!("Endpoint returned HTTP {code}"),
        )
        .param("status", code)),
        Err(e) => bail!(AppError::i18n(
            "account.apiConnectionFailed",
            format!("Connection failed: {e}"),
        )
        .param("cause", e.to_string())),
    };
    let body = resp.body_mut().read_to_string().unwrap_or_default();
    let v: Value = serde_json::from_str(&body).map_err(|_| {
        AppError::i18n(
            "account.apiInvalidModelsResponse",
            "Endpoint did not return a valid model list",
        )
    })?;
    let n = v["data"]
        .as_array()
        .or_else(|| v["models"].as_array())
        .map(|a| a.len());
    n.ok_or_else(|| {
        AppError::i18n(
            "account.apiInvalidModelsResponse",
            "Endpoint did not return a valid model list",
        )
        .into()
    })
}

pub(crate) fn api_key_quota(agent_id: &str, penv: &ProbeEnv) -> Value {
    json!({
        "agent": agent_id,
        "tool": agent_id,
        "accountId": penv.account_id,
        "accountLabel": penv.account_label,
        "authKind": "apiKey",
        "isolation": "isolated",
        "account": {
            "email": penv.identity.email,
            "plan": penv.identity.plan,
        },
        "windows": [],
        "note": "Pay-as-you-go API key billing (no fixed subscription cycle limit)",
        "noteDetail": ErrorDetail::new("quota.apiKeyBillingNote"),
    })
}

fn quota_cache_key(agent: &AgentId, account_id: Option<&str>) -> String {
    match account_id {
        Some(id) => format!("{}:{id}", agent.as_str()),
        None => agent.as_str().to_string(),
    }
}

fn quota_file_path(base_dir: &Path, agent: &AgentId, account_id: &str) -> PathBuf {
    base_dir
        .join("accounts")
        .join(agent.as_str())
        .join(account_id)
        .join("quota.json")
}

/// Read the latest cached quota for an account (in-memory first, then persistent snapshot).
pub fn cached_quota(agent: &AgentId, account_id: &str, base_dir: &Path) -> Option<Value> {
    let key = quota_cache_key(agent, Some(account_id));
    if let Some((_, v)) = QUOTA_CACHE
        .lock()
        .unwrap()
        .as_ref()
        .and_then(|m| m.get(&key))
    {
        return Some(v.clone());
    }
    let raw = std::fs::read_to_string(quota_file_path(base_dir, agent, account_id)).ok()?;
    let v: Value = serde_json::from_str(&raw).ok()?;
    // Hydrate with timestamp 0 so display callers avoid repeated disk reads without
    // letting a persisted snapshot satisfy the in-memory TTL after `clear_account_cache`.
    let mut guard = QUOTA_CACHE.lock().unwrap();
    let map = guard.get_or_insert_with(HashMap::new);
    let (_, cached) = map.entry(key).or_insert_with(|| (0, v));
    Some(cached.clone())
}

#[cfg(test)]
pub(crate) fn has_fresh_cached_quota(agent: &AgentId, account_id: &str) -> bool {
    let key = quota_cache_key(agent, Some(account_id));
    let cache = QUOTA_CACHE.lock().unwrap();
    cache
        .as_ref()
        .and_then(|m| m.get(&key))
        .is_some_and(|(at, _)| *at > 0 && now_ms() - *at < QUOTA_TTL_MS)
}

pub fn clear_account_cache(agent: &AgentId, account_id: &str) {
    let key = quota_cache_key(agent, Some(account_id));
    if let Some(m) = QUOTA_CACHE.lock().unwrap().as_mut() {
        m.remove(&key);
    }
}

pub fn clear_agent_cache(agent: &AgentId) {
    let key = quota_cache_key(agent, None);
    if let Some(m) = QUOTA_CACHE.lock().unwrap().as_mut() {
        m.remove(&key);
    }
}

pub(crate) fn store_quota_cache(
    base_dir: &Path,
    agent: &AgentId,
    account_id: Option<&str>,
    v: &Value,
    at: i64,
) {
    let key = quota_cache_key(agent, account_id);
    QUOTA_CACHE
        .lock()
        .unwrap()
        .get_or_insert_with(HashMap::new)
        .insert(key, (at, v.clone()));
    if let Some(aid) = account_id {
        let p = quota_file_path(base_dir, agent, aid);
        if let Some(parent) = p.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(s) = serde_json::to_string_pretty(v) {
            let _ = std::fs::write(&p, s);
            crate::util::restrict_file(&p);
        }
    }
}

pub(crate) fn enrich_quota(mut v: Value, agent: &AgentId, penv: &ProbeEnv, at: i64) -> Value {
    if v["account"].is_null() {
        v["account"] = json!({});
    }
    let live_email = v["account"]["email"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let prev_email = penv
        .identity
        .email
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let email_changed = live_email
        .zip(prev_email)
        .is_some_and(|(live, prev)| !live.eq_ignore_ascii_case(prev));
    if live_email.is_none() {
        if let Some(e) = &penv.identity.email {
            v["account"]["email"] = json!(e);
        }
    }
    let live_plan = v["account"]["plan"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if live_plan.is_none() && !email_changed {
        if let Some(p) = &penv.identity.plan {
            v["account"]["plan"] = json!(p);
        }
    }
    v["agent"] = json!(agent.as_str());
    v["tool"] = json!(agent.to_legacy_pair().0);
    v["fetchedAt"] = json!(at);
    if let Some(aid) = &penv.account_id {
        v["accountId"] = json!(aid);
    }
    if let Some(lbl) = &penv.account_label {
        v["accountLabel"] = json!(lbl);
    }
    if let Some(ak) = penv.auth_kind {
        v["authKind"] = json!(ak);
    }
    v
}

/// Generic `AiAgent`-driven models probe (prepares `ProbeEnv` and executes `AgentProbe::probe_models_raw`).
pub(crate) async fn models_detailed_for_agent(
    hub: &Arc<Hub>,
    agent: &dyn crate::agents::AiAgent,
    settings: &DaemonSettings,
    account: Option<&str>,
) -> Result<ModelsProbe> {
    let probe_driver = agent.probe().ok_or_else(|| {
        AppError::unsupported(
            "quota.toolUnsupported",
            format!("{} does not support model probing", agent.id().as_str()),
        )
    })?;
    let agent_id = agent.id();
    let resolved = match account {
        Some(id) => Some(hub.accounts.resolve_exact(agent_id, id).ok_or_else(|| {
            AppError::coded(
                error_codes::NOT_FOUND,
                "account.notFound",
                format!("Account {id} not found"),
            )
            .param("id", id)
        })?),
        None => None,
    };
    let host_active = resolved
        .as_ref()
        .filter(|r| r.isolation == AccountIsolation::HostActive)
        .map(|r| r.id.clone());
    if let Some(res) = &resolved {
        if host_active.is_some()
            && hub.accounts.active_account_id(agent_id).as_deref() != Some(res.id.as_str())
        {
            bail!(AppError::coded(
                error_codes::INVALID_PARAMS,
                "account.hostActiveModelsRequiresActivation",
                format!(
                    "{} is a host-active account; activate it first to read its model list",
                    res.label
                ),
            )
            .param("label", res.label.as_str()));
        }
    }
    let mut penv = resolved
        .as_ref()
        .map(ProbeEnv::from_resolved)
        .unwrap_or_default();
    probe_driver.prepare_probe_env(hub, &mut penv, false)?;
    let host_changed = |epoch: u64| {
        host_active.as_deref().is_some_and(|id| {
            hub.accounts.active_account_id(agent_id).as_deref() != Some(id)
                || hub.accounts.host_epoch(agent_id) != epoch
                || hub.logins.login_running(agent_id)
        })
    };
    let epoch = hub.accounts.host_epoch(agent_id);
    if host_changed(epoch) {
        bail!(AppError::busy(
            "account.hostBusyDuringModels",
            format!(
                "{} is switching accounts or signing in; try reading models again once finished",
                agent.id().as_str()
            ),
        )
        .param("tool", agent.id().as_str())
        .param("agent", agent.id().as_str()));
    }
    let probe = match probe_driver.probe_models_raw(settings, &penv) {
        Some(fut) => fut.await?,
        None => {
            bail!(AppError::unsupported(
                "quota.toolUnsupported",
                format!("{} does not support model probing", agent.id().as_str()),
            ));
        }
    };
    if host_changed(epoch) {
        bail!(AppError::busy(
            "account.hostChangedDuringModels",
            "Active account changed while loading the model list; result discarded, please retry",
        ));
    }
    if !probe.commands.is_empty() {
        hub.save_probed_tool_commands(agent_id, &probe.commands, account);
    }
    Ok(ModelsProbe {
        models: probe.models,
        authoritative_efforts: probe.authoritative_efforts,
    })
}

/// Generic `AiAgent`-driven account quota probe (single-flight + cache + agent hooks).
/// Returns `{agent, tool, accountId?, accountLabel?, account:{email,plan}, windows:[...], note?, noteDetail?, fetchedAt}`.
pub async fn quota_for_agent(
    hub: &Arc<Hub>,
    agent: Arc<dyn crate::agents::AiAgent>,
    settings: &DaemonSettings,
    account_id: Option<&str>,
    refresh: bool,
) -> Result<Value> {
    let probe_driver = agent.probe().ok_or_else(|| {
        AppError::unsupported(
            "quota.toolUnsupported",
            format!("{} does not have a unified account quota", agent.id().as_str()),
        )
    })?;
    let agent_id = agent.id();
    let legacy_tool = agent_id.to_legacy_pair().0;
    let resolved = if let Some(aid) = account_id {
        Some(hub.accounts.resolve_exact(agent_id, aid).ok_or_else(|| {
            AppError::coded(
                error_codes::NOT_FOUND,
                "account.notFound",
                format!("Account {aid} not found"),
            )
            .param("id", aid)
        })?)
    } else {
        hub.accounts.resolve(agent_id, None)
    };
    let effective_id = resolved.as_ref().map(|r| r.id.clone());
    let key = quota_cache_key(agent_id, effective_id.as_deref());

    if !refresh {
        let cache = QUOTA_CACHE.lock().unwrap();
        if let Some((at, v)) = cache.as_ref().and_then(|m| m.get(&key)) {
            if *at > 0 && now_ms() - *at < QUOTA_TTL_MS {
                return Ok(v.clone());
            }
        }
    }

    let mut penv = resolved
        .as_ref()
        .map(ProbeEnv::from_resolved)
        .unwrap_or_default();
    probe_driver.prepare_probe_env(hub, &mut penv, true)?;

    // Prevent touching host credentials passively if probing an inactive HostActive OAuth account without refresh.
    if let Some(res) = &resolved {
        let active_id = hub.accounts.active_account_id(agent_id);
        if res.isolation == AccountIsolation::HostActive
            && active_id.as_deref() != Some(res.id.as_str())
        {
            if let Some(mut cached) = cached_quota(agent_id, &res.id, hub.accounts.base_dir()) {
                cached["stale"] = json!(true);
                return Ok(cached);
            }
            return Ok(json!({
                "agent": agent_id.as_str(),
                "tool": legacy_tool,
                "accountId": res.id,
                "accountLabel": res.label,
                "authKind": res.auth_kind,
                "isolation": res.isolation,
                "account": { "email": res.identity.email, "plan": res.identity.plan },
                "windows": [],
                "needsActivationToProbe": true,
                "note": "Host-active account: checked automatically after activating, or click Check All Account Quotas",
                "noteDetail": ErrorDetail::new("quota.hostActiveInactiveNote"),
                "fetchedAt": Value::Null,
            }));
        }
    }

    let hub = hub.clone();
    let settings = settings.clone();
    let flight_key = key.clone();
    quota_flights()
        .run(flight_key, move || async move {
            if !refresh {
                let cache = QUOTA_CACHE.lock().unwrap();
                if let Some((at, v)) = cache.as_ref().and_then(|m| m.get(&key)) {
                    if *at > 0 && now_ms() - *at < QUOTA_TTL_MS {
                        return Ok(v.clone());
                    }
                }
            }
            let p_res = if let Some(drv) = agent.probe() {
                if let Some(fut) = drv.probe_quota_raw(&settings, &penv) {
                    fut.await
                } else {
                    Err(AppError::unsupported(
                        "quota.toolUnsupported",
                        format!("{} does not have a unified account quota", agent.id().as_str()),
                    )
                    .into())
                }
            } else {
                Err(AppError::unsupported(
                    "quota.toolUnsupported",
                    format!("{} does not have a unified account quota", agent.id().as_str()),
                )
                .into())
            };
            let p = match p_res {
                Ok(p) => p,
                Err(e) => {
                    if let (Some(aid), Some(drv)) = (effective_id.as_deref(), agent.probe()) {
                        drv.on_quota_probe_error(&hub, aid, &e);
                    }
                    return Err(e);
                }
            };
            if !p.models.is_empty() {
                hub.remember_agent_models(agent.id(), effective_id.as_deref(), &p.models);
            }
            let raw_v = p.quota.ok_or_else(|| {
                AppError::i18n(
                    "quota.toolNoQuotaReturned",
                    format!("{} did not return quota information", agent.id().as_str()),
                )
                .param("tool", agent.id().as_str())
                .param("agent", agent.id().as_str())
            })?;
            let probed_email = raw_v["account"]["email"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let probed_plan = raw_v["account"]["plan"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let now = now_ms();
            let mut v = enrich_quota(raw_v, agent.id(), &penv, now);
            let mut identity_changed = false;
            if let Some(aid) = &effective_id {
                if v["error"].is_null() {
                    hub.accounts
                        .set_runtime_state(agent.id(), aid, AccountState::Ready, None);
                    identity_changed = hub.accounts.refresh_probed_identity(
                        agent.id(),
                        aid,
                        probed_email.as_deref(),
                        probed_plan.as_deref(),
                    );
                    if identity_changed {
                        if let Some(updated) = hub.accounts.get_stored(agent.id(), aid) {
                            v["accountLabel"] = json!(updated.label);
                        }
                    }
                }
            }
            store_quota_cache(
                hub.accounts.base_dir(),
                agent.id(),
                effective_id.as_deref(),
                &v,
                now,
            );
            if identity_changed {
                hub.publish_accounts_updated(agent.id(), None);
            }
            Ok(v)
        })
        .await
}

fn quota_account_entry(
    acc: &crate::accounts::StoredAccount,
    isolation: AccountIsolation,
    active: bool,
    quota: Option<Value>,
    error: Option<String>,
    error_detail: Option<ErrorDetail>,
) -> Value {
    let mut obj = json!({
        "accountId": acc.id,
        "label": acc.label,
        "authKind": acc.auth_kind,
        "isolation": isolation,
        "active": active,
        "quota": quota,
        "error": error,
    });
    if let Some(d) = error_detail {
        obj["errorDetail"] = serde_json::to_value(d).unwrap_or(Value::Null);
    }
    obj
}

/// Probe/collect quotas across all registered quota-capable agents (and native host defaults where unconfigured).
pub async fn quotas_for_registry(
    hub: &Arc<Hub>,
    agent_filter: Option<&AgentId>,
    refresh: bool,
    refresh_inactive: bool,
) -> Result<Value> {
    let settings = hub.settings.read().unwrap().clone();
    let candidates: Vec<Arc<dyn crate::agents::AiAgent>> = match agent_filter {
        Some(id) => hub
            .agents
            .resolve(id, &settings)
            .filter(|a| a.capabilities(&settings).quota)
            .map(|a| vec![a])
            .unwrap_or_default(),
        None => hub
            .agents
            .builtins()
            .iter()
            .filter(|a| a.capabilities(&settings).quota)
            .cloned()
            .collect(),
    };
    let settings_for_resolve = settings.clone();
    let resolved_cli: Vec<(Arc<dyn crate::agents::AiAgent>, bool)> =
        tokio::task::spawn_blocking(move || {
            candidates
                .into_iter()
                .map(|a| {
                    let has_cli = a.resolve_program(&settings_for_resolve).is_ok();
                    (a, has_cli)
                })
                .collect()
        })
        .await
        .unwrap_or_default();
    let agents_list: Vec<(Arc<dyn crate::agents::AiAgent>, bool)> = if agent_filter.is_some() {
        resolved_cli
    } else {
        resolved_cli
            .into_iter()
            .filter(|(a, has_cli)| {
                let has_acc = !hub.accounts.all_accounts_for_agent(a.id()).is_empty();
                let has_pa = a.provider_auth().is_some_and(|pa| pa.summary_counts().0 > 0);
                *has_cli || has_acc || has_pa
            })
            .collect()
    };

    let mut out_agents = Vec::new();
    for (agent, has_cli) in agents_list {
        let agent_id = agent.id().clone();
        let legacy_tool = agent_id.to_legacy_pair().0;
        let cap = hub.accounts.driver_capabilities(&agent_id);
        let accounts = hub.accounts.all_accounts_for_agent(&agent_id);
        let active_id = hub.accounts.active_account_id(&agent_id);

        if accounts.is_empty() {
            let has_provider_creds = agent
                .provider_auth()
                .is_some_and(|pa| pa.summary_counts().0 > 0);
            let native_res = if has_cli || has_provider_creds {
                Some(quota_for_agent(hub, agent.clone(), &settings, None, refresh).await)
            } else {
                None
            };
            let (native_quota, error, error_detail) = match native_res {
                Some(Ok(q)) => (Some(q), None, None),
                Some(Err(e)) => (None, Some(e.to_string()), err_detail(&e)),
                None => (None, None, None),
            };
            let mut entry = json!({
                "agent": agent_id.as_str(),
                "tool": legacy_tool,
                "oauthIsolation": cap.oauth_isolation,
                "activeAccountId": Value::Null,
                "accounts": [],
                "nativeQuota": native_quota,
                "error": error,
            });
            if let Some(d) = error_detail {
                entry["errorDetail"] = serde_json::to_value(d).unwrap_or(Value::Null);
            }
            out_agents.push(entry);
            continue;
        }

        // Split accounts into concurrently probeable (Isolated / active HostActive / ApiKey)
        // vs inactive HostActive OAuth accounts.
        let mut results: BTreeMap<String, Value> = BTreeMap::new();
        let sem = Arc::new(Semaphore::new(4));
        let mut isolated_tasks = tokio::task::JoinSet::new();
        let mut inactive_host_ids = Vec::new();

        for acc in &accounts {
            let iso = hub.accounts.effective_isolation(&agent_id, acc.auth_kind);
            let is_active = active_id.as_deref() == Some(acc.id.as_str())
                || (active_id.is_none() && accounts.first().map(|a| &a.id) == Some(&acc.id));

            if iso == AccountIsolation::HostActive && !is_active {
                if !refresh_inactive {
                    let cached =
                        cached_quota(&agent_id, &acc.id, hub.accounts.base_dir()).map(|mut q| {
                            let age = now_ms() - q["fetchedAt"].as_i64().unwrap_or(0);
                            if age >= QUOTA_TTL_MS {
                                q["stale"] = json!(true);
                            }
                            q
                        });
                    let q = cached.unwrap_or_else(|| {
                        json!({
                            "agent": agent_id.as_str(),
                            "tool": legacy_tool,
                            "accountId": acc.id,
                            "accountLabel": acc.label,
                            "authKind": acc.auth_kind,
                            "isolation": iso,
                            "account": { "email": acc.identity.email, "plan": acc.identity.plan },
                            "windows": [],
                            "needsActivationToProbe": true,
                            "note": "Host-active account: checked automatically after activating, or click Check All Account Quotas",
                            "noteDetail": ErrorDetail::new("quota.hostActiveInactiveNote"),
                            "fetchedAt": Value::Null,
                        })
                    });
                    results.insert(
                        acc.id.clone(),
                        quota_account_entry(acc, iso, false, Some(q), None, None),
                    );
                } else {
                    inactive_host_ids.push(acc.clone());
                }
                continue;
            }

            let hub_c = hub.clone();
            let agent_c = agent.clone();
            let settings_c = settings.clone();
            let acc_c = acc.clone();
            let sem_c = sem.clone();
            isolated_tasks.spawn(async move {
                let _permit = sem_c.acquire_owned().await.ok();
                let res =
                    quota_for_agent(&hub_c, agent_c, &settings_c, Some(&acc_c.id), refresh).await;
                (acc_c, iso, is_active, res)
            });
        }

        while let Some(joined) = isolated_tasks.join_next().await {
            if let Ok((acc, iso, is_active, res)) = joined {
                let (q, err, err_det) = match res {
                    Ok(q) => (Some(q), None, None),
                    Err(e) => (
                        cached_quota(&agent_id, &acc.id, hub.accounts.base_dir()),
                        Some(e.to_string()),
                        err_detail(&e),
                    ),
                };
                results.insert(
                    acc.id.clone(),
                    quota_account_entry(&acc, iso, is_active, q, err, err_det),
                );
            }
        }

        // Sequential snapshot swap probe for inactive HostActive accounts when explicitly requested.
        if !inactive_host_ids.is_empty() {
            if hub.has_running_host_session(&agent_id) {
                for acc in inactive_host_ids {
                    results.insert(
                        acc.id.clone(),
                        quota_account_entry(
                            &acc,
                            AccountIsolation::HostActive,
                            false,
                            cached_quota(&agent_id, &acc.id, hub.accounts.base_dir()),
                            Some("Active session is running; skipped switch probe".to_string()),
                            Some(ErrorDetail::new("quota.activeSessionSkippedProbe")),
                        ),
                    );
                }
            } else {
                let orig_active = active_id.clone();
                let mut swapped = false;
                for acc in inactive_host_ids {
                    if hub.accounts.activate(&agent_id, &acc.id).is_ok() {
                        swapped = true;
                        let res =
                            quota_for_agent(hub, agent.clone(), &settings, Some(&acc.id), true)
                                .await;
                        let (q, err, err_det) = match res {
                            Ok(q) => (Some(q), None, None),
                            Err(e) => (
                                cached_quota(&agent_id, &acc.id, hub.accounts.base_dir()),
                                Some(e.to_string()),
                                err_detail(&e),
                            ),
                        };
                        results.insert(
                            acc.id.clone(),
                            quota_account_entry(
                                &acc,
                                AccountIsolation::HostActive,
                                false,
                                q,
                                err,
                                err_det,
                            ),
                        );
                    } else {
                        results.insert(
                            acc.id.clone(),
                            quota_account_entry(
                                &acc,
                                AccountIsolation::HostActive,
                                false,
                                cached_quota(&agent_id, &acc.id, hub.accounts.base_dir()),
                                Some(
                                    "Failed to switch account credentials to probe quota"
                                        .to_string(),
                                ),
                                Some(ErrorDetail::new("quota.switchFailedToProbe")),
                            ),
                        );
                    }
                }
                if swapped {
                    if let Some(orig) = orig_active {
                        let _ = hub.accounts.activate(&agent_id, &orig);
                    }
                }
            }
        }

        let ordered: Vec<Value> = accounts
            .iter()
            .filter_map(|a| results.remove(&a.id))
            .collect();
        out_agents.push(json!({
            "agent": agent_id.as_str(),
            "tool": legacy_tool,
            "oauthIsolation": cap.oauth_isolation,
            "activeAccountId": active_id,
            "accounts": ordered,
            "nativeQuota": Value::Null,
        }));
    }

    Ok(json!({ "agents": out_agents, "tools": out_agents }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn probe_core_contains_zero_concrete_agent_branches() {
        let src = include_str!("probe.rs").replace("\r\n", "\n");
        let (prod, _) = src
            .split_once("\n#[cfg(test)]\nmod tests")
            .expect("probe.rs has #[cfg(test)] mod tests");
        assert!(
            prod.lines().count() > 1200,
            "probe.rs guard must cover full production code"
        );
        crate::agents::arch_guards::assert_zero_concrete_agents(
            "probe.rs",
            prod,
            &[
                "ToolKind",
                "agent_ids::",
                "cursor_fallback_auth",
                "kiro_v3",
                "opencode_sweep",
                "antigravity_models",
                "codex_skills",
                "test_acp_agent",
            ],
            &[],
        );
    }

    #[tokio::test]
    async fn quota_flights_dedupes_concurrent_same_key() {
        let flights = Arc::new(QuotaFlights::default());
        let calls = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());

        let c1 = Arc::clone(&calls);
        let e1 = Arc::clone(&entered);
        let r1 = Arc::clone(&release);
        let f1 = Arc::clone(&flights);
        let t1 = tokio::spawn(async move {
            f1.run("antigravity:acc1".into(), move || async move {
                c1.fetch_add(1, Ordering::SeqCst);
                e1.notify_one();
                r1.notified().await;
                Ok(json!({ "ok": 42 }))
            })
            .await
        });

        entered.notified().await;

        let c2 = Arc::clone(&calls);
        let f2 = Arc::clone(&flights);
        let t2 = tokio::spawn(async move {
            f2.run("antigravity:acc1".into(), move || async move {
                c2.fetch_add(1, Ordering::SeqCst);
                Ok(json!({ "ok": 99 }))
            })
            .await
        });

        tokio::task::yield_now().await;
        release.notify_one();

        let (r1, r2) = tokio::join!(t1, t2);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(r1.unwrap().unwrap()["ok"], 42);
        assert_eq!(r2.unwrap().unwrap()["ok"], 42);
        assert!(flights.map.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn quota_flights_propagates_error_and_allows_retry() {
        let flights = Arc::new(QuotaFlights::default());
        let calls = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());

        let c1 = Arc::clone(&calls);
        let e1 = Arc::clone(&entered);
        let r1 = Arc::clone(&release);
        let f1 = Arc::clone(&flights);
        let t1 = tokio::spawn(async move {
            f1.run("antigravity:acc1".into(), move || async move {
                c1.fetch_add(1, Ordering::SeqCst);
                e1.notify_one();
                r1.notified().await;
                bail!("boom")
            })
            .await
        });

        entered.notified().await;

        let c2 = Arc::clone(&calls);
        let f2 = Arc::clone(&flights);
        let t2 = tokio::spawn(async move {
            f2.run("antigravity:acc1".into(), move || async move {
                c2.fetch_add(1, Ordering::SeqCst);
                Ok(json!({ "ok": "unexpected" }))
            })
            .await
        });

        tokio::task::yield_now().await;
        release.notify_one();

        let (r1, r2) = tokio::join!(t1, t2);
        assert!(r1.unwrap().unwrap_err().to_string().contains("boom"));
        assert!(r2.unwrap().unwrap_err().to_string().contains("boom"));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(flights.map.lock().unwrap().is_empty());

        let c3 = Arc::clone(&calls);
        let r3 = flights
            .run("antigravity:acc1".into(), move || async move {
                c3.fetch_add(1, Ordering::SeqCst);
                Ok(json!({ "ok": "recovered" }))
            })
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(r3["ok"], "recovered");
        assert!(flights.map.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn quota_flights_survives_leader_cancellation() {
        let flights = Arc::new(QuotaFlights::default());
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let entered_w = Arc::clone(&entered);
        let release_w = Arc::clone(&release);

        let f1 = Arc::clone(&flights);
        let leader = tokio::spawn(async move {
            f1.run("antigravity:acc1".into(), move || async move {
                entered_w.notify_one();
                release_w.notified().await;
                Ok(json!({ "ok": true }))
            })
            .await
        });

        entered.notified().await;

        let f2 = Arc::clone(&flights);
        let follower = f2.run("antigravity:acc1".into(), || async {
            panic!("follower should share leader's in-flight work");
        });
        tokio::pin!(follower);
        tokio::select! {
            biased;
            _ = &mut follower => panic!("follower finished before release"),
            _ = std::future::ready(()) => {}
        }

        leader.abort();
        let _ = leader.await;

        release.notify_one();
        let r2 = follower.await.unwrap();
        assert_eq!(r2["ok"], true);
        assert!(flights.map.lock().unwrap().is_empty());
    }

    #[test]
    fn acp_probe_drains_post_session_new_commands_and_classifies_before_truncation() {
        struct SuffixProbe;
        impl AcpProbeDialect for SuffixProbe {
            fn classify_skill_command(&self, raw_desc: &str) -> Option<&'static str> {
                if raw_desc.ends_with("(project skill)") {
                    Some("repo")
                } else {
                    None
                }
            }
        }

        // Case 1: available_commands_update arrives AFTER session/new response (e.g. async notification)
        let mut p = AcpProbe::new("/tmp/probe".into(), None, SuffixProbe);
        assert!(matches!(
            p.on_message(&json!({"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}})),
            Step::Send(_)
        ));
        assert!(matches!(
            p.on_message(&json!({
                "jsonrpc": "2.0",
                "id": 2,
                "result": {
                    "sessionId": "s-1",
                    "models": {"availableModels": [{"modelId": "m1", "name": "M1"}]}
                }
            })),
            Step::Drain(d) if d == ACP_COMMANDS_DRAIN
        ));
        let long_desc = format!("{} (project skill)", "x".repeat(230));
        assert!(matches!(
            p.on_message(&json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "s-1",
                    "update": {
                        "sessionUpdate": "available_commands_update",
                        "availableCommands": [
                            {"name": "plan", "description": "Plan mode"},
                            {"name": "my-skill", "description": long_desc}
                        ]
                    }
                }
            })),
            Step::Done
        ));
        assert_eq!(p.out.commands.len(), 2);
        assert_eq!(p.out.commands[0].name, "plan");
        assert_eq!(p.out.commands[0].kind, None);
        assert_eq!(p.out.commands[1].name, "my-skill");
        assert_eq!(p.out.commands[1].kind.as_deref(), Some("skill"));
        assert_eq!(p.out.commands[1].scope.as_deref(), Some("repo"));

        // Case 2: available_commands_update arrives BEFORE session/new response -> finishes immediately without drain
        let mut p2 = AcpProbe::new("/tmp/probe".into(), None, DefaultAcpProbe::default());
        assert!(matches!(
            p2.on_message(&json!({"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}})),
            Step::Send(_)
        ));
        assert!(matches!(
            p2.on_message(&json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "update": {
                        "sessionUpdate": "available_commands_update",
                        "availableCommands": [{"name": "compact", "description": "Compact"}]
                    }
                }
            })),
            Step::Wait
        ));
        assert!(matches!(
            p2.on_message(&json!({
                "jsonrpc": "2.0",
                "id": 2,
                "result": {"sessionId": "s-2", "models": {"availableModels": [{"modelId": "m1", "name": "M1"}]}}
            })),
            Step::Done
        ));
        assert_eq!(p2.out.commands.len(), 1);
        assert_eq!(p2.out.commands[0].name, "compact");

        // Case 3: delete_session_method = Some("session/delete") drains BEFORE sending session/delete;
        // receiving available_commands_update during drain immediately transitions to session/delete.
        let mut p3 = AcpProbe::new(
            "/tmp/probe".into(),
            None,
            DefaultAcpProbe {
                delete_method: Some("session/delete"),
            },
        );
        let _ = p3.on_message(&json!({"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}));
        assert!(matches!(
            p3.on_message(&json!({
                "jsonrpc": "2.0",
                "id": 2,
                "result": {"sessionId": "s-3", "models": {"availableModels": [{"modelId": "m1", "name": "M1"}]}}
            })),
            Step::Drain(d) if d == ACP_COMMANDS_DRAIN
        ));
        let Step::Send(msgs) = p3.on_message(&json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "update": {
                    "sessionUpdate": "available_commands_update",
                    "availableCommands": [{"name": "review", "description": "Review code"}]
                }
            }
        })) else {
            panic!("expected session/delete right after late commands arrived during drain");
        };
        assert_eq!(msgs[0]["id"], 4);
        assert_eq!(msgs[0]["method"], "session/delete");
        assert_eq!(msgs[0]["params"]["sessionId"], "s-3");
        assert!(matches!(
            p3.on_message(&json!({"jsonrpc": "2.0", "id": 4, "result": {}})),
            Step::Done
        ));
        assert_eq!(p3.out.commands.len(), 1);
        assert_eq!(p3.out.commands[0].name, "review");

        // Case 4: delete_session_method = Some("session/delete") with drain timeout sends session/delete
        // once via on_drain_elapsed(), and a subsequent late notification does not re-send session/delete.
        let mut p4 = AcpProbe::new(
            "/tmp/probe".into(),
            None,
            DefaultAcpProbe {
                delete_method: Some("session/delete"),
            },
        );
        let _ = p4.on_message(&json!({"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}));
        assert!(matches!(
            p4.on_message(&json!({
                "jsonrpc": "2.0",
                "id": 2,
                "result": {"sessionId": "s-4", "models": {"availableModels": []}}
            })),
            Step::Drain(d) if d == ACP_COMMANDS_DRAIN
        ));
        // Empty available_commands_update keeps draining.
        assert!(matches!(
            p4.on_message(&json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {"update": {"sessionUpdate": "available_commands_update", "availableCommands": []}}
            })),
            Step::Wait
        ));
        let Step::Send(msgs) = p4.on_drain_elapsed() else {
            panic!("expected session/delete after drain timeout");
        };
        assert_eq!(msgs[0]["id"], 4);
        assert_eq!(msgs[0]["method"], "session/delete");
        // Late notification while delete is in flight still captures commands without sending duplicate delete.
        assert!(matches!(
            p4.on_message(&json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "update": {
                        "sessionUpdate": "available_commands_update",
                        "availableCommands": [{"name": "late", "description": "Late cmd"}]
                    }
                }
            })),
            Step::Wait
        ));
        assert_eq!(p4.out.commands.len(), 1);
        assert_eq!(p4.out.commands[0].name, "late");
        assert!(matches!(
            p4.on_message(&json!({"jsonrpc": "2.0", "id": 4, "result": {}})),
            Step::Done
        ));
    }

    #[test]
    fn rpc_error_message_unwraps_string_and_structured_error_data() {
        assert_eq!(
            rpc_error_message(&json!({
                "jsonrpc": "2.0",
                "id": 2,
                "error": {
                    "code": -32603,
                    "message": "Internal error",
                    "data": "Failed to resolve provider and model: Configuration value not found: PROVIDER_KEY"
                }
            }))
            .as_deref(),
            Some("Failed to resolve provider and model: Configuration value not found: PROVIDER_KEY")
        );
        assert_eq!(
            rpc_error_message(&json!({
                "error": {"code": -32603, "message": "Internal error", "data": "   "}
            }))
            .as_deref(),
            Some("Internal error")
        );
        assert_eq!(
            rpc_error_message(&json!({
                "error": {"code": -32603, "message": "Internal error", "data": {"details": "Detailed cause"}}
            }))
            .as_deref(),
            Some("Detailed cause")
        );
    }

    #[test]
    fn enrich_quota_does_not_backfill_stale_plan_when_live_email_switched() {
        let agent = AgentId::builtin("codex");
        let mut penv = ProbeEnv::default();
        penv.identity.email = Some("alice@example.com".into());
        penv.identity.plan = Some("enterprise".into());

        // Same account without plan in response -> fills cached plan as before.
        let same = enrich_quota(
            json!({"account": {"email": "alice@example.com", "plan": null}, "windows": []}),
            &agent,
            &penv,
            1000,
        );
        assert_eq!(same["account"]["email"], "alice@example.com");
        assert_eq!(same["account"]["plan"], "enterprise");

        // Switched to a different account without plan -> must NOT pollute with Alice's old plan.
        let switched = enrich_quota(
            json!({"account": {"email": "bob@example.com", "plan": null}, "windows": []}),
            &agent,
            &penv,
            1000,
        );
        assert_eq!(switched["account"]["email"], "bob@example.com");
        assert!(switched["account"]["plan"].is_null());
    }

    #[test]
    fn cached_quota_hydrates_disk_snapshot_as_expired_for_ttl() {
        let tmp = tempfile::tempdir().unwrap();
        let agent = AgentId::builtin("test-cache-ttl");
        let aid = "acc_disk_rehydrate";
        let now = now_ms();
        let snapshot = json!({
            "account": { "email": "old@example.com", "plan": "personal" },
            "windows": [],
            "fetchedAt": now,
        });

        store_quota_cache(tmp.path(), &agent, Some(aid), &snapshot, now);
        assert!(has_fresh_cached_quota(&agent, aid));

        // Simulate relogin invalidating the in-memory quota cache while disk quota.json remains.
        clear_account_cache(&agent, aid);
        assert!(!has_fresh_cached_quota(&agent, aid));

        // Simulate `accounts.list` calling `cached_quota`: returns the persisted snapshot for UI
        // display and caches it in memory, but with timestamp 0 so `quota_for_agent(..., false)`
        // will still run a live probe instead of serving stale data for QUOTA_TTL_MS.
        let hydrated = cached_quota(&agent, aid, tmp.path()).expect("disk snapshot returned");
        assert_eq!(hydrated["account"]["email"], "old@example.com");
        assert_eq!(hydrated["fetchedAt"], now);
        assert!(!has_fresh_cached_quota(&agent, aid));

        // Removing the disk file proves subsequent `cached_quota` hits the in-memory cache.
        std::fs::remove_file(quota_file_path(tmp.path(), &agent, aid)).unwrap();
        let from_mem = cached_quota(&agent, aid, tmp.path()).expect("in-memory snapshot returned");
        assert_eq!(from_mem["account"]["email"], "old@example.com");
        assert!(!has_fresh_cached_quota(&agent, aid));

        clear_account_cache(&agent, aid);
    }
}
