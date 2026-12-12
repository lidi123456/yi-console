//! Start a temporary tool process to query the model list and account quota without creating a session (ACP tools need an empty session, created in a dedicated directory).

use crate::adapters::{self, JsonProc};
use crate::hub::Hub;
use crate::util::now_ms;
use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use yi_proto::*;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct QuotaWindow {
    label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    label_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    label_params: Option<serde_json::Map<String, Value>>,
    used_percent: Value,
    resets_at: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    detail_i18n: Option<ErrorDetail>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct QuotaInfo {
    account: Value,
    windows: Vec<QuotaWindow>,
    note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    note_detail: Option<ErrorDetail>,
}

impl QuotaInfo {
    fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or_else(|_| json!({}))
    }
}

fn err_detail(e: &anyhow::Error) -> Option<ErrorDetail> {
    e.chain()
        .find_map(|c| c.downcast_ref::<AppError>())
        .and_then(|a| a.detail.clone())
}

fn label_params_map(pairs: &[(&str, Value)]) -> Option<serde_json::Map<String, Value>> {
    if pairs.is_empty() {
        return None;
    }
    let mut m = serde_json::Map::new();
    for (k, v) in pairs {
        m.insert((*k).to_string(), v.clone());
    }
    Some(m)
}

const TIMEOUT: Duration = Duration::from_secs(30);
/// A model list on its own (the refresh buttons, the new session page): Cursor's session/new alone can take 30 s,
/// and someone is waiting for exactly this answer
const MODELS_TIMEOUT: Duration = Duration::from_secs(90);
/// Every attempt of one model query together (`Hub::refresh_models` retries Cursor); the client waits 120 s for
/// `tools.models` / `session.models`, which leaves time to end the process
pub const MODELS_BUDGET: Duration = Duration::from_secs(100);
/// How long quota results are cached, to avoid restarting processes on every page switch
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

type QuotaFlightRx = tokio::sync::watch::Receiver<Option<std::result::Result<Value, QuotaFlightErr>>>;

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

enum Step {
    Send(Vec<Value>),
    Wait,
    Done,
}

fn probe_dir() -> PathBuf {
    let d = crate::paths::base_dir().join("probe");
    let _ = std::fs::create_dir_all(&d);
    d
}

#[derive(Clone, Default)]
struct ProbeEnv {
    env: BTreeMap<String, String>,
    env_unset: Vec<String>,
    auth_kind: Option<AccountAuthKind>,
    auth_method: Option<String>,
    identity: AccountIdentity,
    account_id: Option<String>,
    account_label: Option<String>,
    cursor_fallback_auth: Option<Vec<u8>>,
}

impl ProbeEnv {
    fn from_resolved(res: &crate::accounts::ResolvedAccount) -> Self {
        Self {
            env: res.env.clone(),
            env_unset: res.env_unset.clone(),
            auth_kind: Some(res.auth_kind),
            auth_method: res.auth_method.clone(),
            identity: res.identity.clone(),
            account_id: Some(res.id.clone()),
            account_label: Some(res.label.clone()),
            cursor_fallback_auth: None,
        }
    }
}

/// Start the process with profile env, send first, then pass each line received to on until Done or timeout
async fn converse(
    tool: ToolKind,
    settings: &DaemonSettings,
    args: &[&str],
    first: Vec<Value>,
    on: impl FnMut(&Value) -> Step,
) -> Result<()> {
    converse_in_env(tool, settings, &ProbeEnv::default(), args, &probe_dir(), TIMEOUT, first, on).await
}

async fn converse_env(
    tool: ToolKind,
    settings: &DaemonSettings,
    penv: &ProbeEnv,
    args: &[&str],
    first: Vec<Value>,
    on: impl FnMut(&Value) -> Step,
) -> Result<()> {
    converse_in_env(tool, settings, penv, args, &probe_dir(), TIMEOUT, first, on).await
}

async fn converse_in_env(
    tool: ToolKind,
    settings: &DaemonSettings,
    penv: &ProbeEnv,
    args: &[&str],
    cwd: &std::path::Path,
    timeout: Duration,
    first: Vec<Value>,
    mut on: impl FnMut(&Value) -> Step,
) -> Result<()> {
    let program = crate::tools::resolve(tool, settings).ok_or_else(|| {
        AppError::coded(
            error_codes::NOT_FOUND,
            "quota.toolNotFound",
            format!("{} was not found on this machine", tool.as_str()),
        )
        .param("tool", tool.as_str())
    })?;
    let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    let mut p = JsonProc::spawn_with_env(&program, &args, cwd, &penv.env, &penv.env_unset)?;
    for m in first {
        p.send(&m).await?;
    }
    let r = tokio::time::timeout(timeout, async {
        while let Ok(Some(line)) = p.stdout.next_line().await {
            let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
            match on(&v) {
                Step::Send(ms) => {
                    for m in ms {
                        p.send(&m).await?;
                    }
                }
                Step::Wait => {}
                Step::Done => return Ok(()),
            }
        }
        bail!(AppError::i18n(
            "quota.toolExitedUnexpectedly",
            format!("{} exited unexpectedly", tool.as_str()),
        )
        .param("tool", tool.as_str()))
    })
    .await;
    let _ = p.finish(true).await;
    match r {
        Ok(r) => r,
        Err(_) => bail!(AppError::timeout(
            "quota.probeTimeout",
            format!("Timed out querying {}", tool.as_str()),
        )
        .param("tool", tool.as_str())),
    }
}

/// Outcome of probing a tool's model catalog.
/// For OpenCode, `authoritative_efforts` records the exact subset of model ids whose `effort` options
/// were actually observed (so a sweep truncated by deadline, error, or v1 `-32601` does not overwrite
/// cached efforts or clear active sessions' effort on unswept models). `None` means every model is complete.
#[derive(Default)]
pub struct ModelsProbe {
    pub models: Vec<ModelOption>,
    pub authoritative_efforts: Option<HashSet<String>>,
}

impl ModelsProbe {
    /// Whether every returned model's effort list was authoritatively inspected by this probe.
    pub fn efforts_complete(&self) -> bool {
        match &self.authoritative_efforts {
            None => true,
            Some(inspected) => !self.models.is_empty() && self.models.iter().all(|m| inspected.contains(&m.id)),
        }
    }
}

/// Per-tool results
#[derive(Default)]
struct Probe {
    models: Vec<ModelOption>,
    authoritative_efforts: Option<HashSet<String>>,
    quota: Option<Value>,
}

async fn claude(settings: &DaemonSettings, penv: &ProbeEnv, want_quota: bool) -> Result<Probe> {
    let mut out = Probe::default();
    let mut account = Value::Null;
    let init = json!({"type":"control_request","request_id":"init","request":{"subtype":"initialize"}});
    converse_env(
        ToolKind::Claude,
        settings,
        penv,
        &["-p", "--input-format", "stream-json", "--output-format", "stream-json", "--verbose"],
        vec![init],
        |v| {
            if v["type"] != "control_response" {
                return Step::Wait;
            }
            let r = &v["response"]["response"];
            match v["response"]["request_id"].as_str() {
                Some("init") => {
                    out.models = adapters::claude::parse_models(r);
                    account = r["account"].clone();
                    if !want_quota {
                        return Step::Done;
                    }
                    Step::Send(vec![json!({"type":"control_request","request_id":"usage",
                        "request":{"subtype":"get_usage"}})])
                }
                Some("usage") => {
                    out.quota = Some(claude_quota(&account, r));
                    Step::Done
                }
                _ => Step::Wait,
            }
        },
    )
    .await?;
    Ok(out)
}

fn claude_quota(account: &Value, r: &Value) -> Value {
    let labels = [
        ("five_hour", "5-hour", "quota.fiveHour"),
        ("seven_day", "Weekly", "quota.weekly"),
        ("seven_day_opus", "Weekly · Opus", "quota.weeklyOpus"),
        ("seven_day_sonnet", "Weekly · Sonnet", "quota.weeklySonnet"),
    ];
    let rl = &r["rate_limits"];
    let windows: Vec<QuotaWindow> = labels
        .iter()
        .filter(|(k, _, _)| rl[*k].is_object())
        .map(|(k, label, key)| QuotaWindow {
            label: (*label).to_string(),
            label_key: Some((*key).to_string()),
            label_params: None,
            used_percent: rl[*k]["utilization"].clone(),
            resets_at: rl[*k]["resets_at"].clone(),
            detail: None,
            detail_i18n: None,
        })
        .collect();
    let unavailable = !r["rate_limits_available"].as_bool().unwrap_or(false);
    QuotaInfo {
        account: json!({"email": account["email"], "plan": account["subscriptionType"]}),
        windows,
        note: unavailable.then(|| {
            "No subscription quota information for this account (e.g. API key billing)".to_string()
        }),
        note_detail: unavailable.then(|| ErrorDetail::new("quota.noSubscriptionQuota")),
    }
    .to_value()
}

const CODEX_LOGIN_EXPIRED: &str =
    "ChatGPT login expired (token expired and cannot be refreshed); click Re-login";
const CODEX_LOGIN_EXPIRED_KEY: &str = "account.chatgptLoginExpired";

async fn codex(settings: &DaemonSettings, penv: &ProbeEnv, want_quota: bool) -> Result<Probe> {
    let mut out = Probe::default();
    let (mut account, mut limits) = (Value::Null, Value::Null);
    let mut requires_auth = false;
    let mut models_error = None;
    let mut waiting = 0;
    let init = json!({"id":1,"method":"initialize",
        "params":{"clientInfo":{"name":crate::adapters::codex::CLIENT_NAME,"title":"Yi Console","version":DAEMON_VERSION}}});
    let timeout = if want_quota { TIMEOUT } else { MODELS_TIMEOUT };
    converse_in_env(ToolKind::Codex, settings, penv, &["app-server"], &probe_dir(), timeout, vec![init], |v| {
        let Some(id) = v["id"].as_u64().filter(|_| v.get("method").is_none()) else {
            return Step::Wait;
        };
        let r = &v["result"];
        match id {
            1 => {
                let mut m = vec![
                    json!({"method":"initialized"}),
                    json!({"id":4,"method":"model/list","params":{}}),
                ];
                waiting = 1;
                if want_quota {
                    m.push(json!({"id":2,"method":"account/read","params":{}}));
                    m.push(json!({"id":3,"method":"account/rateLimits/read"}));
                    waiting = 3;
                }
                return Step::Send(m);
            }
            2 => {
                account = r["account"].clone();
                requires_auth = r["requiresOpenaiAuth"].as_bool().unwrap_or(false);
            }
            3 => limits = r["rateLimits"].clone(),
            4 => match v.get("error") {
                Some(e) => models_error = Some(e["message"].as_str().map(str::to_string).unwrap_or_else(|| e.to_string())),
                None => out.models = adapters::codex::parse_models(r),
            },
            _ => return Step::Wait,
        }
        waiting -= 1;
        if waiting == 0 {
            Step::Done
        } else {
            Step::Wait
        }
    })
    .await?;
    // Codex reports a ChatGPT login whose tokens can't be refreshed as "no account" (and rate limits fail with 401).
    // Say so instead of "no quota (API key billing)". Only for OAuth accounts: API key accounts have no rate limits either.
    if want_quota && penv.auth_kind == Some(AccountAuthKind::Oauth) && account.is_null() && requires_auth {
        bail!(AppError::unauthorized(CODEX_LOGIN_EXPIRED_KEY, CODEX_LOGIN_EXPIRED));
    }
    if want_quota {
        out.quota = Some(codex_quota(&account, &limits));
    } else if let Some(e) = models_error {
        // Only a model query fails on it; a quota check still has its quota
        bail!(AppError::i18n(
            "quota.codexModelsFailed",
            format!("Codex failed to load model list: {e}"),
        )
        .param("cause", e));
    }
    Ok(out)
}

fn parse_codex_skills_rpc(v: &Value, cwd_str: &str) -> Result<Vec<adapters::codex::CodexSkill>> {
    if let Some(e) = v.get("error") {
        // Older Codex builds without `skills/list` return -32601; treat that as an empty skill list.
        if e["code"].as_i64() == Some(-32601) {
            return Ok(vec![]);
        }
        let msg = e["message"]
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| e.to_string());
        bail!(AppError::i18n(
            "quota.codexSkillsFailed",
            format!("Codex failed to load skill list: {msg}"),
        )
        .param("cause", msg));
    }
    Ok(adapters::codex::parse_skills(&v["result"], cwd_str))
}

/// Probe Codex skills for a specific cwd and account when a session has not launched yet.
pub async fn codex_skills(
    hub: &Hub,
    cwd: &Path,
    account_id: Option<&str>,
) -> Result<Vec<adapters::codex::CodexSkill>> {
    let settings = hub.settings.read().unwrap().clone();
    let resolved = account_id
        .and_then(|aid| hub.accounts.resolve_exact(ToolKind::Codex, aid))
        .or_else(|| hub.accounts.resolve(ToolKind::Codex, None));
    let penv = resolved.as_ref().map(ProbeEnv::from_resolved).unwrap_or_default();
    let cwd_str = cwd.display().to_string();
    let extra_roots = adapters::codex::extra_skill_roots_for_env(&penv.env);
    let init = json!({
        "id": 1,
        "method": "initialize",
        "params": {
            "clientInfo": {
                "name": adapters::codex::CLIENT_NAME,
                "title": "Yi Console",
                "version": DAEMON_VERSION
            }
        }
    });
    let mut skills_res: Option<Result<Vec<adapters::codex::CodexSkill>>> = None;
    let mut init_err = false;
    converse_in_env(
        ToolKind::Codex,
        &settings,
        &penv,
        &["app-server"],
        cwd,
        Duration::from_secs(10),
        vec![init],
        |v| {
            let Some(id) = v["id"].as_u64().filter(|_| v.get("method").is_none()) else {
                return Step::Wait;
            };
            match id {
                1 => {
                    if v.get("error").is_some() {
                        init_err = true;
                        return Step::Done;
                    }
                    let mut msgs = vec![json!({"method": "initialized"})];
                    if extra_roots.is_empty() {
                        msgs.push(json!({
                            "id": 3,
                            "method": "skills/list",
                            "params": {"cwds": [cwd_str]}
                        }));
                    } else {
                        msgs.push(json!({
                            "id": 2,
                            "method": "skills/extraRoots/set",
                            "params": {"extraRoots": extra_roots}
                        }));
                    }
                    Step::Send(msgs)
                }
                2 => Step::Send(vec![json!({
                    "id": 3,
                    "method": "skills/list",
                    "params": {"cwds": [cwd_str], "forceReload": true}
                })]),
                3 => {
                    skills_res = Some(parse_codex_skills_rpc(v, &cwd_str));
                    Step::Done
                }
                _ => Step::Wait,
            }
        },
    )
    .await?;
    if init_err {
        bail!(AppError::i18n(
            "quota.codexInitFailed",
            "Codex initialization failed",
        ));
    }
    skills_res.unwrap_or_else(|| {
        Err(AppError::i18n(
            "quota.codexSkillsEmpty",
            "Codex did not return a skill list",
        )
        .into())
    })
}

fn window_label(mins: u64) -> (String, &'static str, Option<serde_json::Map<String, Value>>) {
    match mins {
        300 => ("5-hour".into(), "quota.fiveHour", None),
        10080 => ("Weekly".into(), "quota.weekly", None),
        m if m % 1440 == 0 => {
            let count = m / 1440;
            (format!("{count}-day"), "quota.days", label_params_map(&[("count", json!(count))]))
        }
        m if m % 60 == 0 => {
            let count = m / 60;
            (format!("{count}-hour"), "quota.hours", label_params_map(&[("count", json!(count))]))
        }
        m => (format!("{m}-min"), "quota.minutes", label_params_map(&[("count", json!(m))])),
    }
}

fn codex_quota(account: &Value, rl: &Value) -> Value {
    let windows: Vec<QuotaWindow> = ["primary", "secondary"]
        .iter()
        .filter(|k| rl[**k].is_object())
        .map(|k| {
            let w = &rl[*k];
            let (label, label_key, label_params) =
                window_label(w["windowDurationMins"].as_u64().unwrap_or(0));
            QuotaWindow {
                label,
                label_key: Some(label_key.to_string()),
                label_params,
                used_percent: w["usedPercent"].clone(),
                // seconds -> milliseconds
                resets_at: w["resetsAt"].as_i64().map(|s| json!(s * 1000)).unwrap_or(Value::Null),
                detail: None,
                detail_i18n: None,
            }
        })
        .collect();
    let missing = rl.is_null();
    QuotaInfo {
        account: json!({"email": account["email"], "plan": account["planType"].as_str().or(rl["planType"].as_str())}),
        windows,
        note: missing.then(|| {
            "No quota information for this account (e.g. API key billing)".to_string()
        }),
        note_detail: missing.then(|| ErrorDetail::new("quota.noQuotaInfo")),
    }
    .to_value()
}

fn rpc_error_message(v: &Value) -> Option<String> {
    fn non_empty(field: &Value) -> Option<&str> {
        field.as_str().map(str::trim).filter(|s| !s.is_empty())
    }
    let e = v.get("error")?;
    non_empty(&e["data"]["details"])
        .or_else(|| non_empty(&e["data"]["message"]))
        .or_else(|| non_empty(&e["message"]))
        .map(str::to_string)
        .or_else(|| Some(e.to_string()))
}

fn is_kiro_unsupported_method(v: &Value) -> bool {
    let Some(e) = v.get("error") else {
        return false;
    };
    if e["code"].as_i64() == Some(-32601) {
        return true;
    }
    let details = e["data"]["details"].as_str().unwrap_or("");
    let msg = e["message"].as_str().unwrap_or("");
    details.contains("PersistenceClassification")
        || details.contains("Unknown method")
        || msg.to_ascii_lowercase().contains("method not found")
}

/// Wall-clock budget for OpenCode's sequential per-model `session/set_config_option` effort sweep
/// inside `AcpProbe`, leaving ample headroom before `MODELS_TIMEOUT` (90 s) for `session/delete`.
const OPENCODE_EFFORT_SWEEP_BUDGET: Duration = Duration::from_secs(25);

struct AcpProbe {
    tool: ToolKind,
    cwd: String,
    want_quota: bool,
    explicit_auth: Option<String>,
    kiro_v3: bool,
    kiro_tried_v3: bool,
    kiro_tried_v2: bool,
    opencode_sweep: VecDeque<String>,
    opencode_inflight: Option<(u64, String)>,
    opencode_next_id: u64,
    opencode_deadline: Option<Instant>,
    sid: String,
    out: Probe,
    error: Option<String>,
}

impl AcpProbe {
    fn new(tool: ToolKind, cwd: String, want_quota: bool, explicit_auth: Option<String>) -> Self {
        Self {
            tool,
            cwd,
            want_quota,
            explicit_auth,
            kiro_v3: false,
            kiro_tried_v3: false,
            kiro_tried_v2: false,
            opencode_sweep: VecDeque::new(),
            opencode_inflight: None,
            opencode_next_id: 100,
            opencode_deadline: None,
            sid: String::new(),
            out: Probe::default(),
            error: None,
        }
    }

    fn mark_opencode_inspected(&mut self, model_id: &str) {
        self.out
            .authoritative_efforts
            .get_or_insert_with(HashSet::new)
            .insert(model_id.to_string());
    }

    fn send_next_opencode_model(&mut self) -> Step {
        if self.opencode_deadline.is_some_and(|d| Instant::now() >= d) {
            self.opencode_sweep.clear();
            return self.finish_or_delete();
        }
        let Some(model) = self.opencode_sweep.pop_front() else {
            return self.finish_or_delete();
        };
        let req_id = self.opencode_next_id;
        self.opencode_next_id += 1;
        self.opencode_inflight = Some((req_id, model.clone()));
        Step::Send(vec![json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": "session/set_config_option",
            "params": {"sessionId": self.sid, "configId": "model", "value": model}
        })])
    }

    fn kiro_usage(&self) -> bool {
        self.want_quota && self.tool == ToolKind::Kiro
    }

    fn send_session_new(&self) -> Step {
        Step::Send(vec![json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/new",
            "params": {"cwd": self.cwd, "mcpServers": []}
        })])
    }

    fn send_kiro_v3_usage(&mut self) -> Step {
        self.kiro_tried_v3 = true;
        Step::Send(vec![json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "_kiro/account/getUsage",
            "params": {}
        })])
    }

    fn send_kiro_v2_usage(&mut self) -> Step {
        self.kiro_tried_v2 = true;
        Step::Send(vec![json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "_kiro.dev/commands/execute",
            "params": {"sessionId": self.sid, "command": {"command": "usage", "args": {}}}
        })])
    }

    fn next_after_auth(&mut self) -> Step {
        if self.kiro_usage() && self.kiro_v3 {
            // Kiro v3 (3.x KAS) removed `_kiro.dev/commands/execute` and exposes `_kiro/account/getUsage` without needing a session.
            self.send_kiro_v3_usage()
        } else {
            self.send_session_new()
        }
    }

    fn finish_or_delete(&self) -> Step {
        if self.sid.is_empty() {
            return Step::Done;
        }
        // Every session Qoder, OpenCode (and Kiro v3) creates shows up on disk, so delete it after asking
        if matches!(self.tool, ToolKind::Qoder | ToolKind::Opencode) {
            Step::Send(vec![json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "session/delete",
                "params": {"sessionId": self.sid}
            })])
        } else if self.tool == ToolKind::Kiro && self.kiro_v3 {
            Step::Send(vec![json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "_kiro/session/delete",
                "params": {"sessionId": self.sid}
            })])
        } else {
            Step::Done
        }
    }

    fn handle_kiro_usage_result(&mut self, r: &Value) -> Step {
        if r["success"].as_bool() == Some(false) && r["data"].is_null() {
            let msg = r["message"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or("Failed to retrieve Kiro usage information");
            self.error = Some(msg.to_string());
        } else {
            self.out.quota = Some(kiro_quota(r));
        }
        self.finish_or_delete()
    }

    fn on_message(&mut self, v: &Value) -> Step {
        let Some(id) = v["id"].as_u64().filter(|_| v.get("method").is_none()) else {
            return Step::Wait;
        };
        let r = &v["result"];
        match id {
            1 => {
                if let Some(err) = rpc_error_message(v) {
                    self.error = Some(err);
                    return Step::Done;
                }
                if self.tool == ToolKind::Kiro {
                    self.kiro_v3 = r["agentCapabilities"]["_meta"]["kiro"].is_object();
                }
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
                    if self.kiro_usage() {
                        self.error = Some(err);
                    }
                    return Step::Done;
                }
                self.out.models = if self.tool == ToolKind::Antigravity {
                    adapters::acp::antigravity_models(r)
                } else {
                    adapters::acp::parse_models(r)
                };
                self.sid = r["sessionId"].as_str().unwrap_or("").to_string();
                if self.tool == ToolKind::Opencode && !self.want_quota {
                    // Track exactly which OpenCode models had their effort options observed in this probe.
                    self.out.authoritative_efforts = Some(HashSet::new());
                    let has_config_model = r["configOptions"].as_array().is_some_and(|arr| {
                        arr.iter().any(|o| {
                            o["id"].as_str() == Some("model") || o["category"].as_str() == Some("model")
                        })
                    });
                    if has_config_model {
                        let current = adapters::acp::opencode_config_model_id(r);
                        if let Some(cur_id) = current.as_deref() {
                            // Promote OpenCode's default/active model to index 0 so "Tool Default"
                            // in the new-session picker inherits its exact effort levels.
                            if let Some(pos) = self.out.models.iter().position(|m| m.id == cur_id) {
                                if pos > 0 {
                                    let active = self.out.models.remove(pos);
                                    self.out.models.insert(0, active);
                                }
                                if let Some(eff) = adapters::acp::opencode_effort_option(r) {
                                    self.out.models[0].efforts = eff.levels;
                                }
                                self.mark_opencode_inspected(cur_id);
                            }
                        }
                        if !self.sid.is_empty() && self.out.models.len() > 1 {
                            self.opencode_sweep = self
                                .out
                                .models
                                .iter()
                                .filter(|m| current.as_deref() != Some(m.id.as_str()))
                                .map(|m| m.id.clone())
                                .collect();
                            self.opencode_deadline = Some(Instant::now() + OPENCODE_EFFORT_SWEEP_BUDGET);
                            return self.send_next_opencode_model();
                        }
                    }
                }
                if self.kiro_usage() {
                    self.send_kiro_v2_usage()
                } else {
                    self.finish_or_delete()
                }
            }
            3 => {
                if v.get("error").is_some() {
                    if !self.kiro_tried_v3 && is_kiro_unsupported_method(v) {
                        return self.send_kiro_v3_usage();
                    }
                    self.error = rpc_error_message(v);
                    return self.finish_or_delete();
                }
                self.handle_kiro_usage_result(r)
            }
            5 => {
                if v.get("error").is_some() {
                    if is_kiro_unsupported_method(v) {
                        if !self.kiro_tried_v2 {
                            return if self.sid.is_empty() {
                                self.send_session_new()
                            } else {
                                self.send_kiro_v2_usage()
                            };
                        }
                        self.error = rpc_error_message(v);
                        return self.finish_or_delete();
                    }
                    // The server recognized `_kiro/account/getUsage`, so it speaks v3; clean up any session created earlier.
                    self.kiro_v3 = true;
                    self.error = rpc_error_message(v);
                    return self.finish_or_delete();
                }
                self.kiro_v3 = true;
                self.handle_kiro_usage_result(r)
            }
            4 => Step::Done,
            _ if self.opencode_inflight.as_ref().is_some_and(|(rid, _)| *rid == id) => {
                let (_, target_model) = self.opencode_inflight.take().unwrap();
                if let Some(err) = v.get("error") {
                    if err["code"].as_i64() == Some(-32601) {
                        // Older OpenCode without `session/set_config_option`: stop sweeping cleanly.
                        self.opencode_sweep.clear();
                        return self.finish_or_delete();
                    }
                    return self.send_next_opencode_model();
                }
                let ret_model = adapters::acp::opencode_config_model_id(r);
                let model_id = ret_model.as_deref().unwrap_or(target_model.as_str());
                if r["configOptions"].is_array() && (ret_model.is_none() || model_id == target_model) {
                    let levels = adapters::acp::opencode_effort_option(r)
                        .map(|o| o.levels)
                        .unwrap_or_default();
                    if let Some(m) = self.out.models.iter_mut().find(|m| m.id == model_id) {
                        m.efforts = levels;
                        self.mark_opencode_inspected(model_id);
                    }
                }
                self.send_next_opencode_model()
            }
            _ => Step::Wait,
        }
    }
}

/// Probe a user-configured custom ACP agent (`acp.test` and `tools.models` for `ToolKind::Acp`).
/// Always snapshots stderr and non-JSON stdout before killing the child and scrubs configured env secrets.
pub async fn test_acp_agent(agent: &AcpAgentConfig) -> AcpTestResult {
    let mut res = AcpTestResult {
        ok: false,
        resolved_path: None,
        protocol_version: None,
        agent_name: None,
        agent_version: None,
        capabilities: AcpCapabilitiesSummary::default(),
        auth_methods: vec![],
        models: vec![],
        error: None,
        error_detail: None,
        diagnostics: None,
    };
    let Some(program) = crate::acp_agents::resolve_program(agent) else {
        let cmd = agent.command.trim().to_string();
        res.error = Some(format!("Executable not found on PATH: {cmd}"));
        res.error_detail = Some(ErrorDetail::new("acp.commandNotFound").param("command", cmd));
        return res;
    };
    res.resolved_path = Some(program.display().to_string());
    let cwd = probe_dir();
    let mut p = match JsonProc::spawn_with_env(&program, &agent.args, &cwd, &agent.env, &[]) {
        Ok(p) => p,
        Err(e) => {
            let cause = crate::acp_agents::scrub_secrets(&e.to_string(), &agent.env);
            res.error = Some(format!("Failed to start {}: {cause}", agent.name));
            res.error_detail = Some(
                ErrorDetail::new("process.spawnFailed")
                    .param("program", agent.name.clone())
                    .param("cause", cause),
            );
            return res;
        }
    };

    let init = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": 1,
            "clientCapabilities": adapters::acp::client_capabilities(ToolKind::Acp),
            "clientInfo": {"name": "yi-console", "version": DAEMON_VERSION}
        }
    });
    if let Err(e) = p.send(&init).await {
        let stderr = p.stderr_tail_snapshot();
        let _ = p.finish(true).await;
        res.diagnostics = format_probe_diagnostics(&stderr, &VecDeque::new(), &agent.env);
        res.error = Some(crate::acp_agents::scrub_secrets(&e.to_string(), &agent.env));
        return res;
    }

    let cwd_s = cwd.display().to_string();
    let explicit_auth = agent
        .auth_method
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let mut non_json_stdout: VecDeque<String> = VecDeque::new();
    let mut sid = String::new();
    let mut saw_eof = false;

    let run = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            match p.stdout.next_line().await {
                Ok(Some(line)) => {
                    let Ok(v) = serde_json::from_str::<Value>(&line) else {
                        let trimmed = line.trim();
                        if !trimmed.is_empty() {
                            if non_json_stdout.len() >= adapters::acp::generic::STARTUP_STDOUT_CAP {
                                non_json_stdout.pop_front();
                            }
                            non_json_stdout.push_back(trimmed.to_string());
                        }
                        continue;
                    };
                    let Some(id) = v["id"].as_u64().filter(|_| v.get("method").is_none()) else {
                        continue;
                    };
                    let r = &v["result"];
                    match id {
                        1 => {
                            if let Some(err) = rpc_error_message(&v) {
                                res.error = Some(crate::acp_agents::scrub_secrets(&err, &agent.env));
                                break;
                            }
                            res.protocol_version = r["protocolVersion"].as_u64();
                            res.agent_name = r["agentInfo"]["name"]
                                .as_str()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string);
                            res.agent_version = r["agentInfo"]["version"]
                                .as_str()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string);
                            let caps = &r["agentCapabilities"];
                            res.capabilities.image =
                                caps["promptCapabilities"]["image"].as_bool().unwrap_or(false);
                            res.capabilities.load_session =
                                caps["loadSession"].as_bool().unwrap_or(false);
                            res.capabilities.resume =
                                caps["sessionCapabilities"]["resume"].is_object();
                            res.capabilities.list =
                                caps["sessionCapabilities"]["list"].is_object();
                            res.capabilities.http_mcp =
                                caps["mcpCapabilities"]["http"].as_bool().unwrap_or(false);
                            res.auth_methods = r["authMethods"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .filter_map(|m| {
                                    m["id"]
                                        .as_str()
                                        .or_else(|| m["name"].as_str())
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                        .map(str::to_string)
                                })
                                .collect();
                            let next = if let Some(mid) = explicit_auth.as_deref() {
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": 99,
                                    "method": "authenticate",
                                    "params": {"methodId": mid}
                                })
                            } else {
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": 2,
                                    "method": "session/new",
                                    "params": {"cwd": cwd_s, "mcpServers": []}
                                })
                            };
                            if let Err(e) = p.send(&next).await {
                                res.error = Some(crate::acp_agents::scrub_secrets(&e.to_string(), &agent.env));
                                break;
                            }
                        }
                        99 => {
                            if let Some(err) = rpc_error_message(&v) {
                                res.error = Some(crate::acp_agents::scrub_secrets(&err, &agent.env));
                                break;
                            }
                            let next = json!({
                                "jsonrpc": "2.0",
                                "id": 2,
                                "method": "session/new",
                                "params": {"cwd": cwd_s, "mcpServers": []}
                            });
                            if let Err(e) = p.send(&next).await {
                                res.error = Some(crate::acp_agents::scrub_secrets(&e.to_string(), &agent.env));
                                break;
                            }
                        }
                        2 => {
                            if let Some(err) = rpc_error_message(&v) {
                                let mut msg = crate::acp_agents::scrub_secrets(&err, &agent.env);
                                let lower = msg.to_lowercase();
                                if lower.contains("auth")
                                    || lower.contains("login")
                                    || msg.contains("401")
                                    || msg.contains("403")
                                {
                                    if let Some(hint) = agent
                                        .login_hint
                                        .as_deref()
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                    {
                                        msg.push_str(&format!("\nRun `{hint}` on this machine to sign in first"));
                                    }
                                }
                                res.error = Some(msg);
                                break;
                            }
                            sid = r["sessionId"].as_str().unwrap_or("").to_string();
                            let mut models = adapters::acp::parse_models(r);
                            let cur_model = adapters::acp::config_model_option(r)
                                .and_then(|(_, cur)| cur)
                                .or_else(|| r["models"]["currentModelId"].as_str().map(str::to_string));
                            if let Some(eff) = adapters::acp::config_effort_option(r) {
                                if !eff.levels.is_empty() {
                                    res.capabilities.thought_level = true;
                                }
                                if let Some(cur_id) = cur_model.as_deref() {
                                    if let Some(pos) = models.iter().position(|m| m.id == cur_id) {
                                        models[pos].efforts = eff.levels;
                                        if pos > 0 {
                                            let active = models.remove(pos);
                                            models.insert(0, active);
                                        }
                                    }
                                }
                            }
                            let legacy_plan = r["modes"]["availableModes"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .filter_map(|m| m["id"].as_str())
                                .any(|id| id.to_ascii_lowercase().contains("plan"));
                            let config_plan = adapters::acp::config_mode_option(r)
                                .and_then(|(_, plan, _)| plan)
                                .is_some();
                            res.capabilities.plan_mode = legacy_plan || config_plan;
                            res.models = models;
                            res.ok = true;
                            if !sid.is_empty() {
                                let _ = p
                                    .send(&json!({
                                        "jsonrpc": "2.0",
                                        "id": 4,
                                        "method": "session/delete",
                                        "params": {"sessionId": sid}
                                    }))
                                    .await;
                                // Best-effort short wait for session/delete reply
                                let _ = tokio::time::timeout(Duration::from_secs(2), async {
                                    while let Ok(Some(line)) = p.stdout.next_line().await {
                                        if let Ok(v) = serde_json::from_str::<Value>(&line) {
                                            if v["id"].as_u64() == Some(4) {
                                                break;
                                            }
                                        }
                                    }
                                })
                                .await;
                            }
                            break;
                        }
                        4 => break,
                        _ => {}
                    }
                }
                Ok(None) | Err(_) => {
                    saw_eof = true;
                    break;
                }
            }
        }
    })
    .await;

    let stderr = p.stderr_tail_snapshot();
    let _ = p.finish(true).await;
    res.diagnostics = format_probe_diagnostics(&stderr, &non_json_stdout, &agent.env);

    if !res.ok && res.error.is_none() {
        if run.is_err() {
            res.error = Some(format!(
                "{} did not complete ACP handshake within 60 seconds",
                agent.name
            ));
            res.error_detail = Some(
                ErrorDetail::new("acp.startupTimeout").param("name", agent.name.clone()),
            );
        } else if saw_eof {
            res.error = Some(format!(
                "{} exited before completing ACP handshake",
                agent.name
            ));
            res.error_detail = Some(
                ErrorDetail::new("quota.toolExitedUnexpectedly").param("tool", agent.name.clone()),
            );
        }
    }
    res
}

fn format_probe_diagnostics(
    stderr: &[String],
    stdout: &VecDeque<String>,
    env: &BTreeMap<String, String>,
) -> Option<String> {
    let mut parts = Vec::new();
    if !stderr.is_empty() {
        let s = crate::acp_agents::scrub_secrets(&stderr.join("\n"), env);
        parts.push(format!("stderr:\n{}", crate::util::truncate(&s, 2000)));
    }
    if !stdout.is_empty() {
        let lines: Vec<&str> = stdout.iter().map(String::as_str).collect();
        let s = crate::acp_agents::scrub_secrets(&lines.join("\n"), env);
        parts.push(format!("non-JSON stdout:\n{}", crate::util::truncate(&s, 2000)));
    }
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

pub async fn acp_agent_models(agent: &AcpAgentConfig) -> Result<Vec<ModelOption>> {
    let res = test_acp_agent(agent).await;
    if res.ok {
        return Ok(res.models);
    }
    if let Some(detail) = res.error_detail {
        let msg = res.error.unwrap_or_else(|| format!("Failed to probe {}", agent.name));
        bail!(AppError {
            code: error_codes::INTERNAL,
            message: msg,
            detail: Some(detail),
        });
    }
    bail!(res.error.unwrap_or_else(|| format!("Failed to probe {}", agent.name)))
}

/// Cursor / Kiro / Qoder / CodeBuddy / Antigravity: create an empty session to get the model list; Kiro queries `_kiro/account/getUsage` (v3) or `/usage` via `_kiro.dev/commands/execute` (v2)
async fn acp(tool: ToolKind, settings: &DaemonSettings, penv: &ProbeEnv, want_quota: bool) -> Result<Probe> {
    let cwd = probe_dir().display().to_string();
    let init = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,
        "clientCapabilities":adapters::acp::client_capabilities(tool),
        "clientInfo":{"name":"yi-console","version":DAEMON_VERSION}}});
    let mut state = AcpProbe::new(tool, cwd, want_quota, penv.auth_method.clone());
    let timeout = if want_quota { TIMEOUT } else { MODELS_TIMEOUT };
    converse_in_env(tool, settings, penv, &[adapters::acp::acp_arg(tool)], &probe_dir(), timeout, vec![init], |v| {
        state.on_message(v)
    })
    .await?;
    if let Some(err) = state.error {
        bail!("{err}");
    }
    Ok(state.out)
}

/// Pi: launch an ephemeral `pi --mode rpc --no-session` process to fetch available models without leaving a session file.
async fn pi_models(settings: &DaemonSettings, penv: &ProbeEnv) -> Result<Probe> {
    let mut out = Probe::default();
    let req = json!({"id": "probe-models", "type": "get_available_models"});
    converse_in_env(
        ToolKind::Pi,
        settings,
        penv,
        &["--mode", "rpc", "--no-session"],
        &probe_dir(),
        MODELS_TIMEOUT,
        vec![req],
        |v| {
            if v["type"] == "response" && v["id"] == "probe-models" {
                if v["success"].as_bool() == Some(true) {
                    out.models = adapters::pi::parse_models(&v["data"]["models"]);
                }
                Step::Done
            } else {
                Step::Wait
            }
        },
    )
    .await?;
    Ok(out)
}

/// Cursor lists a model's parameters only after a session switches to it. Switch an empty session to `model`,
/// read them, and switch back, since Cursor remembers the last model for its next session. `cwd` is the
/// session's directory: Cursor refuses to set up a session in some directories ("Failed to initialize session services")
pub async fn cursor_model_config(
    hub: &Arc<Hub>,
    settings: &DaemonSettings,
    model: &str,
    cwd: &std::path::Path,
    account_id: Option<&str>,
) -> Result<Vec<ModelConfigOption>> {
    let resolved = hub.accounts.resolve(ToolKind::Cursor, account_id);
    if let Some(res) = &resolved {
        if res.auth_kind == AccountAuthKind::Oauth {
            hub.accounts.ensure_cursor_oauth_host_clean(&res.id)?;
        }
    }
    let penv = resolved.as_ref().map(ProbeEnv::from_resolved).unwrap_or_default();
    let init = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,
        "clientCapabilities":adapters::acp::client_capabilities(ToolKind::Cursor),
        "clientInfo":{"name":"yi-console","version":DAEMON_VERSION}}});
    let set = |id: u64, sid: &str, value: &str| json!({"jsonrpc":"2.0","id":id,"method":"session/set_config_option",
        "params":{"sessionId":sid,"configId":"model","value":value}});
    let (mut sid, mut original) = (String::new(), None::<String>);
    let mut found: Result<Vec<ModelConfigOption>> = Err(AppError::i18n(
        "quota.cursorNoModelConfig",
        "Cursor did not return model parameters",
    )
    .into());
    let cwd_s = cwd.display().to_string();
    converse_in_env(ToolKind::Cursor, settings, &penv, &["acp"], cwd, Duration::from_secs(90), vec![init], |v| {
        let Some(id) = v["id"].as_u64().filter(|_| v.get("method").is_none()) else { return Step::Wait };
        let r = &v["result"];
        let error = v["error"]["data"]["message"].as_str().or(v["error"]["message"].as_str()).map(str::to_string);
        match id {
            1 => Step::Send(vec![json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":cwd_s,"mcpServers":[]}})]),
            2 => {
                if let Some(e) = error { found = Err(anyhow!("{e}")); return Step::Done; }
                sid = r["sessionId"].as_str().unwrap_or("").to_string();
                original = adapters::acp::config_params(r).and_then(|(m, _)| m);
                Step::Send(vec![set(3, &sid, model)])
            }
            // A failed switch is often Cursor's own model list request failing; try once more
            3 if error.is_some() => Step::Send(vec![set(4, &sid, model)]),
            3 | 4 => {
                if let Some(e) = error { found = Err(anyhow!("{e}")); return Step::Done; }
                found = adapters::acp::config_params(r)
                    .map(|(_, p)| p)
                    .ok_or_else(|| {
                        AppError::i18n(
                            "quota.cursorNoModelConfig",
                            "Cursor did not return model parameters",
                        )
                        .into()
                    });
                match original.as_deref().filter(|o| *o != model) {
                    Some(o) => Step::Send(vec![set(5, &sid, o)]),
                    None => Step::Done,
                }
            }
            5 => Step::Done,
            _ => Step::Wait,
        }
    })
    .await?;
    found
}

fn kiro_quota(r: &Value) -> Value {
    let d = &r["data"];
    let reset = match &d["billingCycleReset"] {
        Value::String(s) if s.is_empty() || s.eq_ignore_ascii_case("unknown") => Value::Null,
        v => v.clone(),
    };
    let windows: Vec<QuotaWindow> = d["usageBreakdowns"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|b| {
            let (label, label_key) = match b["displayName"].as_str().filter(|s| !s.is_empty()) {
                Some(name) => (name.to_string(), None),
                None => ("Usage".to_string(), Some("quota.usage".to_string())),
            };
            let used_f = b["used"].as_f64().unwrap_or(0.0);
            let limit_f = b["limit"].as_f64().unwrap_or(0.0);
            let has_limit = b["hasLimit"].as_bool().unwrap_or(true);
            let used = fmt_num(used_f);
            let (detail, detail_i18n) = if has_limit {
                (Some(format!("{used} / {}", fmt_num(limit_f))), None)
            } else {
                (
                    Some(format!("{used} / Unlimited")),
                    Some(ErrorDetail::new("quota.usedOfUnlimited").param("used", used)),
                )
            };
            let used_percent = if !b["percentage"].is_null() {
                b["percentage"].clone()
            } else if has_limit && limit_f > 0.0 {
                json!((used_f / limit_f * 1000.0).round() / 10.0)
            } else {
                Value::Null
            };
            QuotaWindow {
                label,
                label_key,
                label_params: None,
                used_percent,
                resets_at: reset.clone(),
                detail,
                detail_i18n,
            }
        })
        .collect();
    let note = if r.is_null() || d.is_null() {
        r["message"].as_str().map(str::to_string)
    } else {
        None
    };
    let plan = d["planName"]
        .as_str()
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("unknown"));
    QuotaInfo {
        account: json!({"plan": plan}),
        windows,
        note,
        note_detail: None,
    }
    .to_value()
}

/// The signed-in email from `kiro-cli whoami --format json` (first line `{"accountType", "email", "region", "startUrl"}`,
/// followed by the profile as plain text); Kiro's login rows don't hold it
async fn kiro_whoami_email(settings: &DaemonSettings, penv: &ProbeEnv) -> Option<String> {
    let program = crate::tools::resolve(ToolKind::Kiro, settings)?;
    let args = ["whoami".to_string(), "--format".to_string(), "json".to_string()];
    let mut cmd: tokio::process::Command = adapters::std_command(&program, &args).into();
    for k in &penv.env_unset {
        cmd.env_remove(k);
    }
    for (k, v) in &penv.env {
        cmd.env(k, v);
    }
    cmd.stdin(std::process::Stdio::null()).kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    let out = tokio::time::timeout(TIMEOUT, cmd.output()).await.ok()?.ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let v: Value = serde_json::from_str(text.lines().find(|l| l.trim_start().starts_with('{'))?).ok()?;
    v["email"].as_str().filter(|s| !s.is_empty()).map(str::to_string)
}

fn fmt_num(x: f64) -> String {
    if x.fract() == 0.0 {
        format!("{x:.0}")
    } else {
        format!("{x:.2}")
    }
}

fn cursor_api_endpoint(penv: &ProbeEnv) -> String {
    penv.env
        .get("CURSOR_API_ENDPOINT")
        .or_else(|| penv.env.get("CURSOR_API_BASE_URL"))
        .map(String::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .or_else(|| crate::tools::host_env_var("CURSOR_API_ENDPOINT"))
        .or_else(|| crate::tools::host_env_var("CURSOR_API_BASE_URL"))
        .unwrap_or_else(|| "https://api2.cursor.sh".to_string())
        .trim_end_matches('/')
        .to_string()
}

fn cursor_auth_api_key(bytes: &[u8]) -> Option<String> {
    crate::accounts::cursor_auth_api_key(bytes)
}

/// Validate a `CURSOR_API_KEY` on save/capture:
/// - Rejects HTTP 401/403 immediately with a clear invalid-key error.
/// - Returns `Ok(Some((identity, raw_quota)))` when the Cursor API responds.
/// - Returns `Ok(None)` on offline / transport errors so offline setup still works.
pub fn verify_cursor_api_key(
    api_key: &str,
    base_url: Option<&str>,
) -> Result<Option<(AccountIdentity, Value)>> {
    let key = api_key.trim();
    if key.is_empty() {
        return Ok(None);
    }
    let endpoint = base_url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| crate::tools::host_env_var("CURSOR_API_ENDPOINT"))
        .or_else(|| crate::tools::host_env_var("CURSOR_API_BASE_URL"))
        .unwrap_or_else(|| "https://api2.cursor.sh".to_string())
        .trim_end_matches('/')
        .to_string();
    let url = format!("{endpoint}/auth/exchange_user_api_key");
    let resp = ureq::post(&url)
        .header("Content-Type", "application/json")
        .header("Authorization", &format!("Bearer {key}"))
        .config()
        .timeout_global(Some(Duration::from_secs(12)))
        .build()
        .send(&b"{}"[..]);
    let mut resp = match resp {
        Ok(r) => r,
        Err(ureq::Error::StatusCode(401 | 403)) => bail!(AppError::unauthorized(
            "account.cursorApiKeyInvalid",
            "CURSOR_API_KEY is invalid or lacks permission",
        )),
        Err(ureq::Error::StatusCode(code)) => bail!(AppError::i18n(
            "account.cursorApiKeyVerifyHttp",
            format!("CURSOR_API_KEY verification failed (HTTP {code})"),
        )
        .param("status", code)),
        Err(_) => return Ok(None),
    };
    let Ok(body) = resp.body_mut().read_to_string() else {
        return Ok(None);
    };
    let Ok(v) = serde_json::from_str::<Value>(&body) else {
        return Ok(None);
    };
    let Some(token) = v["accessToken"].as_str().filter(|t| !t.is_empty()) else {
        bail!(AppError::unauthorized(
            "account.cursorApiKeyExchangeFailed",
            "Failed to exchange CURSOR_API_KEY for an access token",
        ));
    };
    let Ok(q) = cursor_usage_with_token(&endpoint, token) else {
        return Ok(None);
    };
    let email = q["account"]["email"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    let plan = q["account"]["plan"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    let ident = AccountIdentity {
        account_key: email.clone(),
        email,
        plan,
        workspace: base_url
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from),
    };
    Ok(Some((ident, q)))
}

pub fn cache_verified_cursor_quota(base_dir: &Path, acc: &AccountProfileView, raw_quota: Value) {
    let now = now_ms();
    let penv = ProbeEnv {
        auth_kind: Some(acc.auth_kind),
        identity: acc.identity.clone(),
        account_id: Some(acc.id.clone()),
        account_label: Some(acc.label.clone()),
        ..Default::default()
    };
    let enriched = enrich_quota(raw_quota, ToolKind::Cursor, &penv, now);
    store_quota_cache(base_dir, ToolKind::Cursor, Some(&acc.id), &enriched, now);
}

fn cursor_token_from_bytes(bytes: &[u8]) -> Result<String> {
    let auth: Value = serde_json::from_slice(bytes)?;
    auth["accessToken"]
        .as_str()
        .filter(|t| !t.is_empty())
        .map(String::from)
        .ok_or_else(|| {
            AppError::unauthorized("account.cursorNotLoggedIn", "cursor-agent is not signed in")
                .into()
        })
}

fn cursor_exchange_api_key(endpoint: &str, api_key: &str) -> Result<String> {
    let url = format!("{endpoint}/auth/exchange_user_api_key");
    let mut resp = ureq::post(&url)
        .header("Content-Type", "application/json")
        .header("Authorization", &format!("Bearer {api_key}"))
        .config()
        .timeout_global(Some(Duration::from_secs(15)))
        .build()
        .send(&b"{}"[..])
        .map_err(|e| match e {
            ureq::Error::StatusCode(401 | 403) => AppError::unauthorized(
                "account.cursorApiKeyInvalid",
                "CURSOR_API_KEY is invalid or lacks permission",
            )
            .into(),
            e => anyhow!("{e}"),
        })?;
    let v: Value = serde_json::from_str(&resp.body_mut().read_to_string()?)?;
    v["accessToken"]
        .as_str()
        .filter(|t| !t.is_empty())
        .map(String::from)
        .ok_or_else(|| {
            AppError::unauthorized(
                "account.cursorApiKeyExchangeFailed",
                "Failed to exchange CURSOR_API_KEY for an access token",
            )
            .into()
        })
}

fn cursor_call_at(endpoint: &str, token: &str, method: &str) -> Result<Value> {
    let url = format!("{endpoint}/aiserver.v1.DashboardService/{method}");
    let mut resp = ureq::post(&url)
        .header("Content-Type", "application/json")
        .header("Connect-Protocol-Version", "1")
        .header("Authorization", &format!("Bearer {token}"))
        .config()
        .timeout_global(Some(Duration::from_secs(15)))
        .build()
        .send(&b"{}"[..])
        .map_err(|e| match e {
            ureq::Error::StatusCode(401 | 403) => AppError::unauthorized(
                "account.cursorLoginExpired",
                "Login expired; run cursor-agent once to refresh authentication",
            )
            .into(),
            e => anyhow!("{e}"),
        })?;
    Ok(serde_json::from_str(&resp.body_mut().read_to_string()?)?)
}

fn cursor_usage_with_token(endpoint: &str, token: &str) -> Result<Value> {
    let usage = cursor_call_at(endpoint, token, "GetCurrentPeriodUsage")?;
    let plan = cursor_call_at(endpoint, token, "GetPlanInfo").unwrap_or(Value::Null);
    let hard = cursor_call_at(endpoint, token, "GetHardLimit").unwrap_or(Value::Null);
    let me = cursor_call_at(endpoint, token, "GetMe").unwrap_or(Value::Null);
    let mut q = cursor_quota(&usage, &plan, &hard);
    if let Some(email) = me["email"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        q["account"]["email"] = json!(email);
    }
    Ok(q)
}

async fn cursor_api_key_account(
    api_key: &str,
    endpoint: &str,
    identity: &AccountIdentity,
) -> Result<Value> {
    let key = api_key.to_string();
    let ep = endpoint.to_string();
    let mut q = tokio::task::spawn_blocking(move || {
        let token = cursor_exchange_api_key(&ep, &key)?;
        cursor_usage_with_token(&ep, &token)
    })
    .await??;
    if q["account"]["email"].is_null() {
        if let Some(email) = &identity.email {
            q["account"]["email"] = json!(email);
        }
    }
    if q["account"]["plan"].is_null() {
        if let Some(plan) = &identity.plan {
            q["account"]["plan"] = json!(plan);
        }
    }
    Ok(q)
}

/// Cursor: resolve host `CURSOR_API_KEY` precedence, or isolated OAuth account from `cursor-agent about` + DashboardService.
async fn cursor_account(settings: &DaemonSettings, penv: &ProbeEnv) -> Result<Value> {
    let endpoint = cursor_api_endpoint(penv);
    if penv.auth_kind.is_none() {
        if let Some(env_key) = crate::tools::host_env_var("CURSOR_API_KEY") {
            return cursor_api_key_account(&env_key, &endpoint, &penv.identity).await;
        }
        if let Ok(bytes) = std::fs::read(cursor_auth_file()) {
            if let Some(file_key) = cursor_auth_api_key(&bytes) {
                return cursor_api_key_account(&file_key, &endpoint, &penv.identity).await;
            }
        }
    }

    // If host auth.json was overwritten by a CURSOR_API_KEY run, probe the OAuth snapshot directly instead of touching disk.
    if penv.auth_kind == Some(AccountAuthKind::Oauth) {
        if let Ok(bytes) = std::fs::read(cursor_auth_file()) {
            if crate::accounts::cursor_bytes_are_api_key(&bytes) {
                if let Some(clean_bytes) = &penv.cursor_fallback_auth {
                    let token = cursor_token_from_bytes(clean_bytes)?;
                    let ep = endpoint.clone();
                    let mut q = tokio::task::spawn_blocking(move || cursor_usage_with_token(&ep, &token)).await??;
                    if q["account"]["email"].is_null() {
                        if let Some(email) = &penv.identity.email {
                            q["account"]["email"] = json!(email);
                        }
                    }
                    return Ok(q);
                }
                bail!(AppError::unauthorized(
                    "account.cursorCredentialsAreApiKey",
                    "Saved credentials for this Cursor OAuth account are an API key instead of a web OAuth login; click Re-login in Account Manager to authorize",
                ));
            }
        }
    }

    let program = crate::tools::resolve(ToolKind::Cursor, settings).ok_or_else(|| {
        AppError::coded(
            error_codes::NOT_FOUND,
            "quota.toolNotFound",
            "cursor was not found on this machine",
        )
        .param("tool", ToolKind::Cursor.as_str())
    })?;
    let mut cmd: tokio::process::Command =
        adapters::std_command(&program, &["about".to_string()]).into();
    for k in &penv.env_unset {
        cmd.env_remove(k);
    }
    for (k, v) in &penv.env {
        cmd.env(k, v);
    }
    cmd.stdin(std::process::Stdio::null()).kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    let out = tokio::time::timeout(TIMEOUT, cmd.output())
        .await
        .map_err(|_| {
            AppError::timeout("quota.probeTimeout", "Timed out querying cursor")
                .param("tool", ToolKind::Cursor.as_str())
        })??;
    let text = String::from_utf8_lossy(&out.stdout);
    let field = |name: &str| {
        text.lines()
            .find_map(|l| l.trim().strip_prefix(name).map(|v| v.trim().to_string()))
            .filter(|v| !v.is_empty())
    };
    let email = field("User Email");
    let tier = field("Subscription Tier");
    // Same as /usage in cursor-agent: query the backend with the token it saved at login
    let ep = endpoint.clone();
    match tokio::task::spawn_blocking(move || cursor_usage(&ep)).await? {
        Ok(mut q) => {
            if q["account"]["plan"].is_null() {
                q["account"]["plan"] = json!(tier);
            }
            if q["account"]["email"].is_null() || email.is_some() {
                if let Some(e) = email {
                    q["account"]["email"] = json!(e);
                }
            }
            Ok(q)
        }
        Err(e) => Ok(QuotaInfo {
            account: json!({"email": email, "plan": tier}),
            windows: vec![],
            note: Some(format!(
                "Failed to read usage: {e}. You can also run /usage in cursor-agent or check cursor.com/dashboard"
            )),
            note_detail: Some(
                ErrorDetail::new("quota.cursorUsageReadFailed")
                    .param_cause("cause", err_detail(&e), e.to_string()),
            ),
        }
        .to_value()),
    }
}

/// Where cursor-agent keeps its login info (matching its own implementation)
fn cursor_auth_file() -> std::path::PathBuf {
    let home = crate::paths::home();
    if cfg!(windows) {
        std::env::var("APPDATA")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| home.join("AppData").join("Roaming"))
            .join("Cursor")
            .join("auth.json")
    } else if cfg!(target_os = "macos") {
        home.join(".cursor").join("auth.json")
    } else {
        std::env::var("XDG_CONFIG_HOME")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| home.join(".config"))
            .join("cursor")
            .join("auth.json")
    }
}

fn cursor_usage(endpoint: &str) -> Result<Value> {
    let path = cursor_auth_file();
    let bytes = std::fs::read(&path).map_err(|_| {
        AppError::unauthorized(
            "account.cursorAuthFileNotFound",
            "cursor-agent login credentials not found",
        )
    })?;
    let token = cursor_token_from_bytes(&bytes)?;
    cursor_usage_with_token(endpoint, &token)
}

/// Amounts are in cents, times are millisecond strings
fn cursor_quota(usage: &Value, plan: &Value, hard: &Value) -> Value {
    let num = |v: &Value| v.as_f64().or_else(|| v.as_str().and_then(|s| s.parse().ok()));
    let reset = num(&usage["billingCycleEnd"])
        .filter(|v| *v > 0.0)
        .or_else(|| num(&plan["planInfo"]["billingCycleEnd"]))
        .map(|v| json!(v as i64))
        .unwrap_or(Value::Null);
    let pu = &usage["planUsage"];
    let mut windows: Vec<QuotaWindow> = vec![];
    // Same as cursor-agent's /usage: three percentages for total plan usage, Auto, and named models (API)
    if pu.is_object() {
        let used = num(&pu["includedSpend"]).unwrap_or(0.0);
        let limit = num(&pu["limit"]).unwrap_or(0.0);
        let pct = num(&pu["totalPercentUsed"]).or((limit > 0.0).then(|| used / limit * 100.0));
        windows.push(QuotaWindow {
            label: "Plan Usage".to_string(),
            label_key: Some("quota.planUsage".to_string()),
            label_params: None,
            used_percent: json!(pct),
            resets_at: reset.clone(),
            detail: None,
            detail_i18n: None,
        });
        for (k, label, label_key) in [
            ("autoPercentUsed", "Auto Models", "quota.autoModels"),
            ("apiPercentUsed", "Named Models (API)", "quota.namedModelsApi"),
        ] {
            windows.push(QuotaWindow {
                label: label.to_string(),
                label_key: Some(label_key.to_string()),
                label_params: None,
                used_percent: json!(num(&pu[k]).unwrap_or(0.0)),
                resets_at: reset.clone(),
                detail: None,
                detail_i18n: None,
            });
        }
    }
    // Pay-as-you-go, using cursor-agent's rules (fields with 0 values may be omitted in proto3 JSON)
    let sl = &usage["spendLimitUsage"];
    let used = num(&sl["individualUsed"]).unwrap_or(0.0) / 100.0;
    let own = num(&sl["individualLimit"]).map(|c| if c > 0.0 { Some(c / 100.0) } else { None });
    let hard_obj = hard.is_object() && !hard.as_object().unwrap().is_empty();
    let no_ubp = hard["noUsageBasedAllowed"].as_bool() == Some(true);
    let hard_limit = num(&hard["hardLimit"]).unwrap_or(0.0);
    enum Od {
        Fixed(f64),
        Unlimited,
        Disabled,
        Unknown,
    }
    let od = if sl["limitType"] == "team" {
        match own {
            Some(Some(l)) => Od::Fixed(l),
            Some(None) => Od::Disabled,
            None if hard_obj => {
                if no_ubp || hard_limit <= 0.0 {
                    Od::Disabled
                } else {
                    Od::Unlimited
                }
            }
            None if num(&sl["pooledLimit"]).unwrap_or(0.0) > 0.0 => Od::Unlimited,
            None => Od::Unknown,
        }
    } else if !hard_obj {
        match own {
            Some(Some(l)) => Od::Fixed(l),
            Some(None) => Od::Disabled,
            None => Od::Unknown,
        }
    } else if no_ubp {
        Od::Disabled
    } else if hard_limit >= 2147483647.0 {
        Od::Unlimited
    } else if hard_limit > 0.0 {
        Od::Fixed(hard_limit)
    } else {
        Od::Disabled
    };
    let money = |d: f64| format!("${d:.2}");
    let (pct, detail, detail_i18n) = match od {
        Od::Fixed(l) => (
            Some(used / l * 100.0),
            format!("{} / {}", money(used), money(l)),
            None,
        ),
        Od::Unlimited => {
            let amt = money(used);
            (
                None,
                format!("Used {amt}, unlimited"),
                Some(ErrorDetail::new("quota.usedUnlimited").param("used", amt)),
            )
        }
        Od::Disabled if used > 0.0 => {
            let amt = money(used);
            (
                None,
                format!("Used {amt}, disabled"),
                Some(ErrorDetail::new("quota.usedDisabled").param("used", amt)),
            )
        }
        Od::Disabled => (
            None,
            "Disabled".to_string(),
            Some(ErrorDetail::new("quota.disabled")),
        ),
        Od::Unknown => {
            if used > 0.0 {
                let amt = money(used);
                (
                    None,
                    format!("Used {amt}"),
                    Some(ErrorDetail::new("quota.usedAmount").param("used", amt)),
                )
            } else {
                (
                    None,
                    "Unavailable".to_string(),
                    Some(ErrorDetail::new("quota.unavailable")),
                )
            }
        }
    };
    if sl.is_object() || hard_obj {
        windows.push(QuotaWindow {
            label: "Pay-as-you-go".to_string(),
            label_key: Some("quota.payAsYouGo".to_string()),
            label_params: None,
            used_percent: json!(pct),
            resets_at: reset,
            detail: Some(detail),
            detail_i18n,
        });
    }
    let (note, note_detail) = if pu.is_object() {
        (None, None)
    } else {
        (
            Some(
                "Usage breakdown is unavailable via CLI for this plan; check cursor.com/dashboard"
                    .to_string(),
            ),
            Some(ErrorDetail::new("quota.cursorPlanCliUnavailable")),
        )
    };
    QuotaInfo {
        account: json!({"plan": plan["planInfo"]["planName"]}),
        windows,
        note,
        note_detail,
    }
    .to_value()
}

/// Qoder: send get_usage_info over the stream-json control protocol to get the credit quota (--no-session-persistence avoids leaving an empty session)
async fn qoder_account(settings: &DaemonSettings, penv: &ProbeEnv) -> Result<Value> {
    let mut account = Value::Null;
    let mut quota = Value::Null;
    let init = json!({"type":"control_request","request_id":"init","request":{"subtype":"initialize"}});
    converse_env(
        ToolKind::Qoder,
        settings,
        penv,
        &["-p", "--no-session-persistence", "--input-format", "stream-json", "--output-format", "stream-json"],
        vec![init],
        |v| {
            if v["type"] != "control_response" {
                return Step::Wait;
            }
            let r = &v["response"]["response"];
            match v["response"]["request_id"].as_str() {
                Some("init") => {
                    account = r["account"].clone();
                    Step::Send(vec![json!({"type":"control_request","request_id":"usage",
                        "request":{"subtype":"get_usage_info"}})])
                }
                Some("usage") => {
                    quota = qoder_quota(&account, r);
                    Step::Done
                }
                _ => Step::Wait,
            }
        },
    )
    .await?;
    Ok(quota)
}

fn qoder_quota(account: &Value, r: &Value) -> Value {
    let u = &r["usage"];
    let reset = u["expiresAt"].as_i64().filter(|v| *v > 0).map(|v| json!(v)).unwrap_or(Value::Null);
    let mut windows: Vec<QuotaWindow> = vec![];
    let push_pkg = |windows: &mut Vec<QuotaWindow>,
                    label: &str,
                    label_key: Option<&str>,
                    q: &Value,
                    total_key: &str,
                    resets_at: &Value| {
        let total = q[total_key].as_f64().unwrap_or(0.0);
        let used = q["used"].as_f64().unwrap_or(0.0);
        if total <= 0.0 && used <= 0.0 {
            return;
        }
        let pct = q["percentage"].as_f64().or((total > 0.0).then(|| used / total * 100.0));
        windows.push(QuotaWindow {
            label: label.to_string(),
            label_key: label_key.map(str::to_string),
            label_params: None,
            used_percent: json!(pct),
            resets_at: resets_at.clone(),
            detail: Some(format!("{} / {}", fmt_num(used), fmt_num(total))),
            detail_i18n: None,
        });
    };
    if u["userQuota"].is_object() {
        push_pkg(&mut windows, "Plan Credits", Some("quota.planCredits"), &u["userQuota"], "total", &reset);
    }
    if u["addOnQuota"].is_object() {
        push_pkg(&mut windows, "Add-on Credits", Some("quota.addOnCredits"), &u["addOnQuota"], "total", &Value::Null);
    }
    if u["orgResourcePackage"].is_object() {
        push_pkg(&mut windows, "Team Resource Pack", Some("quota.teamResourcePack"), &u["orgResourcePackage"], "cap", &reset);
    }
    for p in u["dedicatedResourcePackages"].as_array().into_iter().flatten() {
        if p["available"].as_bool() == Some(false) {
            continue;
        }
        let upstream_label = p["displayLabels"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|l| l["dimension"] == "title")
            .and_then(|l| {
                l["valueI18n"]["en-US"]
                    .as_str()
                    .or_else(|| l["valueI18n"]["en"].as_str())
                    .or_else(|| l["value"].as_str())
                    .or_else(|| l["valueI18n"]["zh-CN"].as_str())
            })
            .or_else(|| p["name"].as_str())
            .filter(|s| !s.is_empty());
        let (label, label_key) = match upstream_label {
            Some(l) => (l, None),
            None => ("Dedicated Resource Pack", Some("quota.dedicatedResourcePack")),
        };
        let pkg_reset = p["expiresAt"].as_i64().filter(|v| *v > 0).map(|v| json!(v)).unwrap_or(Value::Null);
        push_pkg(&mut windows, label, label_key, p, "total", &pkg_reset);
    }
    let (note, note_detail) = if windows.is_empty() {
        if let Some(raw_err) = r["usage_error"].as_str().filter(|s| !s.is_empty()) {
            (Some(raw_err.to_string()), None)
        } else {
            (
                Some(
                    "No quota details returned for this account; check qoder.com/account/usage"
                        .to_string(),
                ),
                Some(ErrorDetail::new("quota.qoderNoDetails")),
            )
        }
    } else {
        (None, None)
    };
    QuotaInfo {
        account: json!({
            "email": account["email"].as_str().or(account["name"].as_str()),
            "plan": account["subscriptionType"],
        }),
        windows,
        note,
        note_detail,
    }
    .to_value()
}

/// CodeBuddy: get the login token from ACP's `_codebuddy.ai/getUserInfo`, then query the backend for credit and resource pack totals
async fn codebuddy_account(settings: &DaemonSettings) -> Result<Value> {
    let mut user = Value::Null;
    let init = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,
        "clientCapabilities":{"fs":{"readTextFile":false,"writeTextFile":false},"terminal":false},
        "clientInfo":{"name":"yi-console","version":DAEMON_VERSION}}});
    converse(ToolKind::Codebuddy, settings, &["--acp"], vec![init], |v| {
        let Some(id) = v["id"].as_u64().filter(|_| v.get("method").is_none()) else {
            return Step::Wait;
        };
        let r = &v["result"];
        match id {
            1 => Step::Send(vec![json!({"jsonrpc":"2.0","id":2,"method":"_codebuddy.ai/getUserInfo","params":{}})]),
            2 => {
                user = r["userInfo"].clone();
                Step::Done
            }
            _ => Step::Wait,
        }
    })
    .await?;
    let email = user["userNickname"]
        .as_str()
        .or(user["userName"].as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let ent_name = user["enterpriseName"].as_str().filter(|s| !s.is_empty()).map(str::to_string);
    match tokio::task::spawn_blocking(move || codebuddy_usage(&user)).await? {
        Ok(q) => Ok(q),
        Err(e) => Ok(QuotaInfo {
            account: json!({"email": email, "plan": ent_name}),
            windows: vec![],
            note: Some(format!("Failed to read usage: {e}")),
            note_detail: Some(
                ErrorDetail::new("quota.usageReadFailed")
                    .param_cause("cause", err_detail(&e), e.to_string()),
            ),
        }
        .to_value()),
    }
}

/// Antigravity: `agy -p /usage` answers without starting a turn, and `--output-format json`
/// carries the data under `command.data` (the slash command never reaches the model)
async fn antigravity_account(settings: &DaemonSettings, penv: &ProbeEnv) -> Result<Value> {
    let mut data = Value::Null;
    converse_env(ToolKind::Antigravity, settings, penv, &["-p", "/usage", "--output-format", "json"], vec![], |v| {
        if v.get("status").is_none() {
            return Step::Wait;
        }
        data = v.clone();
        Step::Done
    })
    .await?;
    if data["status"] != "SUCCESS" {
        if let Some(err) = data["error"].as_str().filter(|e| !e.is_empty()) {
            bail!("{err}");
        }
        bail!(AppError::i18n(
            "quota.agyNoQuota",
            "agy did not return quota data",
        ));
    }
    let mut q = antigravity_quota(&data["command"]["data"]);
    if let Some(email) = &penv.identity.email {
        q["account"]["email"] = json!(email);
    }
    if let Some(plan) = &penv.identity.plan {
        q["account"]["plan"] = json!(plan);
    }
    Ok(q)
}

/// `/usage` data: groups of models sharing a 5-hour and a weekly bucket, each with remaining_fraction and reset_time
fn antigravity_quota(usage: &Value) -> Value {
    let mut windows: Vec<QuotaWindow> = vec![];
    for g in usage["groups"].as_array().into_iter().flatten() {
        // "Gemini Models" -> "Gemini", "Claude and GPT models" -> "Claude / GPT": the cards are narrow
        let group = g["name"]
            .as_str()
            .unwrap_or("")
            .trim_end_matches(" Models")
            .trim_end_matches(" models")
            .replace(" and ", " / ");
        for b in g["buckets"].as_array().into_iter().flatten() {
            let (label, label_key, label_params) = match b["window"].as_str() {
                Some("5h") if group.is_empty() => {
                    ("5-hour".to_string(), Some("quota.fiveHour".to_string()), None)
                }
                Some("5h") => (
                    format!("{group} 5-hour"),
                    Some("quota.groupFiveHour".to_string()),
                    label_params_map(&[("group", json!(group))]),
                ),
                Some("weekly") if group.is_empty() => {
                    ("Weekly".to_string(), Some("quota.weekly".to_string()), None)
                }
                Some("weekly") => (
                    format!("{group} Weekly"),
                    Some("quota.groupWeekly".to_string()),
                    label_params_map(&[("group", json!(group))]),
                ),
                _ => {
                    let window = b["name"].as_str().unwrap_or("");
                    let lbl = if group.is_empty() {
                        window.to_string()
                    } else {
                        format!("{group} {window}")
                    };
                    (lbl, None, None)
                }
            };
            let used = b["remaining_fraction"].as_f64().map(|r| ((1.0 - r) * 1000.0).round() / 10.0);
            let resets_at = match &b["reset_time"] {
                Value::String(s) if crate::util::parse_iso(s).is_some_and(|ms| ms > 0) => Value::String(s.clone()),
                Value::Number(n) if n.as_i64().is_some_and(|ms| ms > 0) => Value::Number(n.clone()),
                _ => Value::Null,
            };
            windows.push(QuotaWindow {
                label,
                label_key,
                label_params,
                used_percent: json!(used),
                resets_at,
                detail: None,
                detail_i18n: None,
            });
        }
    }
    QuotaInfo {
        account: json!({}),
        windows,
        note: None,
        note_detail: None,
    }
    .to_value()
}

#[derive(Debug, Default)]
struct OpencodeUsageSlice {
    windows: Vec<QuotaWindow>,
    plan: Option<String>,
    identity: Option<String>,
}

fn json_epoch_ms(v: &Value) -> Value {
    let ms = v.as_i64().or_else(|| v.as_f64().map(|f| f as i64));
    match ms {
        Some(n) if n > 0 => json!(n),
        _ => Value::Null,
    }
}

fn round_pct(v: f64) -> f64 {
    (v.clamp(0.0, 100.0) * 10.0).round() / 10.0
}

/// Parse OpenCode v2 `GET /api/experimental/usage/limits` `data` object (`UsageLimits.Info`).
fn parse_opencode_usage_limits(data: &Value) -> OpencodeUsageSlice {
    let mut out = OpencodeUsageSlice::default();
    if !data.is_object() {
        return out;
    }
    let workspace = &data["workspace"];
    out.identity = workspace["name"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| workspace["id"].as_str().map(str::trim).filter(|s| !s.is_empty()))
        .map(str::to_string);

    let mut has_go = false;
    if let Some(go) = data["go"].as_object() {
        for (field, fallback_label, label_key) in [
            ("rolling", "OpenCode Go · Rolling", "quota.opencodeGoRolling"),
            ("weekly", "OpenCode Go · Weekly", "quota.opencodeGoWeekly"),
            ("monthly", "OpenCode Go · Monthly", "quota.opencodeGoMonthly"),
        ] {
            if let Some(m) = go.get(field).filter(|v| v.is_object()) {
                has_go = true;
                let pct = m["percent"].as_f64().map(round_pct);
                out.windows.push(QuotaWindow {
                    label: fallback_label.to_string(),
                    label_key: Some(label_key.to_string()),
                    label_params: None,
                    used_percent: json!(pct),
                    resets_at: json_epoch_ms(&m["resetsAt"]),
                    detail: None,
                    detail_i18n: None,
                });
            }
        }
    }

    let mut has_budgets = false;
    for b in data["budgets"].as_array().into_iter().flatten() {
        if !b.is_object() {
            continue;
        }
        has_budgets = true;
        let spent = b["spent"].as_f64().unwrap_or(0.0);
        let limit = b["limit"].as_f64().unwrap_or(0.0);
        let scope_label = {
            let model_names: Vec<&str> = b["models"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|m| {
                    m["name"]
                        .as_str()
                        .or_else(|| m["modelID"].as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                })
                .collect();
            let vendors: Vec<&str> = b["vendors"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()))
                .collect();
            if !model_names.is_empty() {
                if model_names.len() <= 2 {
                    Some(model_names.join(", "))
                } else {
                    Some(format!("{}, {} +{}", model_names[0], model_names[1], model_names.len() - 2))
                }
            } else if !vendors.is_empty() {
                Some(vendors.join(", "))
            } else {
                None
            }
        };
        let (label, label_key, label_params) = match scope_label {
            Some(scope) => (
                format!("Console Budget · {scope}"),
                Some("quota.opencodeBudgetScope".to_string()),
                label_params_map(&[("scope", json!(scope))]),
            ),
            None => (
                "Console Budget".to_string(),
                Some("quota.opencodeBudgetAll".to_string()),
                None,
            ),
        };
        let (used_percent, detail, detail_i18n) = if limit > 0.0 {
            (
                json!(round_pct(spent / limit * 100.0)),
                Some(format!("${spent:.2} / ${limit:.2}")),
                None,
            )
        } else {
            let used_str = format!("${spent:.2}");
            (
                Value::Null,
                Some(format!("Used {used_str}")),
                Some(ErrorDetail::new("quota.usedAmount").param("used", used_str)),
            )
        };
        out.windows.push(QuotaWindow {
            label,
            label_key,
            label_params,
            used_percent,
            resets_at: json_epoch_ms(&b["resetsAt"]),
            detail,
            detail_i18n,
        });
    }

    out.plan = if has_go {
        Some("OpenCode Go".to_string())
    } else if has_budgets {
        Some("OpenCode Console".to_string())
    } else {
        None
    };
    out
}

/// Extract optional `(chatgpt_account_id, email)` from an OpenAI OAuth JWT payload without logging secrets.
fn decode_jwt_chatgpt_claims(jwt: &str) -> (Option<String>, Option<String>) {
    use base64::Engine;
    let mut parts = jwt.split('.');
    let _header = parts.next();
    let Some(payload_b64) = parts.next() else {
        return (None, None);
    };
    let Ok(bytes) = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload_b64)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(payload_b64))
    else {
        return (None, None);
    };
    let Ok(v) = serde_json::from_slice::<Value>(&bytes) else {
        return (None, None);
    };
    let account_id = v["https://api.openai.com/auth"]["chatgpt_account_id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let email = v["https://api.openai.com/profile"]["email"]
        .as_str()
        .or_else(|| v["email"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    (account_id, email)
}

fn format_chatgpt_plan(plan_type: Option<&str>) -> Option<String> {
    let raw = plan_type.map(str::trim).filter(|s| !s.is_empty())?;
    let pretty = match raw.to_ascii_lowercase().as_str() {
        "plus" => "ChatGPT Plus".to_string(),
        "pro" => "ChatGPT Pro".to_string(),
        "team" => "ChatGPT Team".to_string(),
        "enterprise" => "ChatGPT Enterprise".to_string(),
        "free" => "ChatGPT Free".to_string(),
        _ => format!("ChatGPT {raw}"),
    };
    Some(pretty)
}

/// Parse ChatGPT `GET /backend-api/wham/usage` response into quota windows.
fn parse_chatgpt_wham_usage(v: &Value, fallback_email: Option<&str>) -> OpencodeUsageSlice {
    let mut out = OpencodeUsageSlice::default();
    if !v.is_object() {
        return out;
    }
    let rl = &v["rate_limit"];
    for key in ["primary_window", "secondary_window"] {
        let Some(w) = rl.get(key).filter(|o| o.is_object()) else {
            continue;
        };
        let secs = w["limit_window_seconds"].as_u64().unwrap_or(0);
        let mins = secs.div_ceil(60);
        let (label, label_key, label_params) = match mins {
            300 => (
                "ChatGPT 5-hour".to_string(),
                Some("quota.groupFiveHour".to_string()),
                label_params_map(&[("group", json!("ChatGPT"))]),
            ),
            10080 => (
                "ChatGPT Weekly".to_string(),
                Some("quota.groupWeekly".to_string()),
                label_params_map(&[("group", json!("ChatGPT"))]),
            ),
            m if m > 0 => {
                let (wlbl, _, _) = window_label(m);
                (format!("ChatGPT {wlbl}"), None, None)
            }
            _ => (
                if key == "primary_window" {
                    "ChatGPT 5-hour".to_string()
                } else {
                    "ChatGPT Weekly".to_string()
                },
                Some(if key == "primary_window" {
                    "quota.groupFiveHour".to_string()
                } else {
                    "quota.groupWeekly".to_string()
                }),
                label_params_map(&[("group", json!("ChatGPT"))]),
            ),
        };
        let used_percent = w["used_percent"]
            .as_f64()
            .map(round_pct)
            .map(|p| json!(p))
            .unwrap_or(Value::Null);
        let resets_at = w["reset_at"]
            .as_i64()
            .filter(|&n| n > 0)
            .map(|n| json!(if n > 1_000_000_000_000 { n } else { n * 1000 }))
            .unwrap_or(Value::Null);
        out.windows.push(QuotaWindow {
            label,
            label_key,
            label_params,
            used_percent,
            resets_at,
            detail: None,
            detail_i18n: None,
        });
    }
    out.plan = format_chatgpt_plan(v["plan_type"].as_str())
        .or_else(|| (!out.windows.is_empty()).then(|| "ChatGPT".to_string()));
    out.identity = v["email"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| fallback_email.map(str::trim).filter(|s| !s.is_empty()))
        .map(str::to_string);
    out
}

async fn fetch_opencode_console_limits(settings: &DaemonSettings) -> Result<OpencodeUsageSlice> {
    let prog = crate::tools::resolve(ToolKind::Opencode, settings).ok_or_else(|| {
        AppError::coded(error_codes::NOT_FOUND, "quota.toolNotFound", "opencode was not found on this machine")
            .param("tool", "opencode")
    })?;
    let args = vec![
        "api".to_string(),
        "--standalone".to_string(),
        "GET".to_string(),
        "/api/experimental/usage/limits".to_string(),
    ];
    let mut cmd: tokio::process::Command = adapters::std_command(&prog, &args).into();
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    let child = cmd.spawn().map_err(|e| anyhow!("Failed to run opencode api: {e}"))?;
    let out = tokio::time::timeout(Duration::from_secs(20), child.wait_with_output())
        .await
        .map_err(|_| {
            AppError::i18n("quota.probeTimeout", "Timed out querying opencode").param("tool", "opencode")
        })??;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let msg = stderr
            .lines()
            .rev()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("opencode api exited with error");
        bail!("{msg}");
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Ok(OpencodeUsageSlice::default());
    }
    let v: Value = serde_json::from_str(trimmed).map_err(|_| {
        AppError::i18n("quota.backendInvalidQuotaData", "Backend did not return valid quota data")
    })?;
    Ok(parse_opencode_usage_limits(&v["data"]))
}

fn fetch_chatgpt_wham_usage(oauth: &crate::provider_auth::ActiveOAuthToken) -> Result<OpencodeUsageSlice> {
    let (jwt_acct, jwt_email) = decode_jwt_chatgpt_claims(&oauth.access);
    let account_id = oauth.account_id.as_deref().or(jwt_acct.as_deref());
    let mut req = ureq::get("https://chatgpt.com/backend-api/wham/usage")
        .header("Accept", "application/json")
        .header("User-Agent", "opencode/2.5.1")
        .header("Authorization", &format!("Bearer {}", oauth.access));
    if let Some(aid) = account_id.filter(|s| !s.is_empty()) {
        req = req.header("ChatGPT-Account-Id", aid);
    }
    let mut resp = req
        .config()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(12)))
        .build()
        .call()?;
    let status = resp.status().as_u16();
    if status == 401 || status == 403 {
        bail!(AppError::unauthorized(CODEX_LOGIN_EXPIRED_KEY, CODEX_LOGIN_EXPIRED));
    }
    let body = resp.body_mut().read_to_string().unwrap_or_default();
    if !(200..300).contains(&status) {
        bail!("ChatGPT usage endpoint returned HTTP {status}");
    }
    let v: Value = serde_json::from_str(&body).map_err(|_| {
        AppError::i18n("quota.backendInvalidQuotaData", "Backend did not return valid quota data")
    })?;
    Ok(parse_chatgpt_wham_usage(&v, jwt_email.as_deref()))
}

fn build_opencode_quota(
    console: Option<Result<OpencodeUsageSlice>>,
    chatgpt: Option<Result<OpencodeUsageSlice>>,
    providers_label: Option<String>,
    has_any_auth: bool,
) -> Result<Value> {
    let mut windows = Vec::new();
    let mut plans = Vec::new();
    let mut identities = Vec::new();
    let mut first_err: Option<anyhow::Error> = None;

    for slice_res in [console, chatgpt].into_iter().flatten() {
        match slice_res {
            Ok(slice) => {
                windows.extend(slice.windows);
                if let Some(p) = slice.plan {
                    if !plans.contains(&p) {
                        plans.push(p);
                    }
                }
                if let Some(id) = slice.identity {
                    if !identities.contains(&id) {
                        identities.push(id);
                    }
                }
            }
            Err(e) => {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
    }

    // Do not turn a total probe failure into a cached Ok(QuotaInfo); let probe::quota skip caching and surface the error.
    if windows.is_empty() {
        if let Some(e) = first_err {
            return Err(e);
        }
    }

    let plan_val = if !plans.is_empty() {
        json!(plans.join(" · "))
    } else if windows.is_empty() {
        providers_label.map(|s| json!(s)).unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    let email_val = if !identities.is_empty() {
        json!(identities.join(" · "))
    } else {
        Value::Null
    };

    let (note, note_detail) = if let Some(e) = first_err {
        // Partial success: keep the windows that succeeded and surface the secondary source failure beneath them.
        (
            Some(format!("Failed to read usage: {e}")),
            Some(
                ErrorDetail::new("quota.usageReadFailed")
                    .param_cause("cause", err_detail(&e), e.to_string()),
            ),
        )
    } else if !windows.is_empty() {
        (None, None)
    } else if has_any_auth {
        (
            Some("Connected via API key or third-party providers (no OpenCode Go or ChatGPT OAuth subscription quota)".to_string()),
            Some(ErrorDetail::new("quota.opencodeApiKeyOnlyNote")),
        )
    } else {
        (
            Some("No OpenCode account or providers connected yet; open Account Manager to sign in or add an API key".to_string()),
            Some(ErrorDetail::new("quota.opencodeNotConnected")),
        )
    };

    Ok(QuotaInfo {
        account: json!({
            "plan": plan_val,
            "email": email_val,
        }),
        windows,
        note,
        note_detail,
    }
    .to_value())
}

/// Probe OpenCode quota: OpenCode Go / Console budgets via `opencode api --standalone GET /api/experimental/usage/limits`
/// plus optional ChatGPT OAuth quota when OpenCode holds an active `openai` OAuth credential.
async fn opencode_account(settings: &DaemonSettings) -> Result<Value> {
    let (creds, env_vars, providers_label, openai_oauth) = tokio::task::spawn_blocking(|| {
        let db = crate::adapters::acp::opencode::opencode_db_path();
        let creds = db
            .as_deref()
            .map(crate::provider_auth::read_opencode_credentials)
            .unwrap_or_default();
        let env_vars = crate::provider_auth::opencode_detected_env_vars();
        let providers_label = db
            .as_deref()
            .and_then(|p| crate::provider_auth::opencode_tool_summary_from_db(p).1);
        let openai_oauth = db
            .as_deref()
            .and_then(|p| crate::provider_auth::read_active_oauth_token(p, "openai"));
        (creds, env_vars, providers_label, openai_oauth)
    })
    .await?;

    let has_opencode_console = creds.iter().any(|c| c.provider_id.eq_ignore_ascii_case("opencode"))
        || env_vars.iter().any(|v| v == "OPENCODE_API_KEY");
    let has_any_auth = !creds.is_empty() || !env_vars.is_empty();

    let console_fut = async {
        if has_opencode_console {
            Some(fetch_opencode_console_limits(settings).await)
        } else {
            None
        }
    };
    let chatgpt_fut = async {
        if let Some(oauth) = openai_oauth {
            match tokio::task::spawn_blocking(move || fetch_chatgpt_wham_usage(&oauth)).await {
                Ok(res) => Some(res),
                Err(e) => Some(Err(anyhow!("ChatGPT quota task failed: {e}"))),
            }
        } else {
            None
        }
    };

    let (console_res, chatgpt_res) = tokio::join!(console_fut, chatgpt_fut);
    build_opencode_quota(console_res, chatgpt_res, providers_label, has_any_auth)
}

async fn refresh_pi_bearer_token(settings: &DaemonSettings, provider_id: &str) -> Option<String> {
    let prog = crate::tools::resolve(ToolKind::Pi, settings)?;
    let args = vec![
        "auth".to_string(),
        "print-bearer-token".to_string(),
        "--provider".to_string(),
        provider_id.to_string(),
    ];
    let mut cmd: tokio::process::Command = adapters::std_command(&prog, &args).into();
    crate::proctree::prepare(&mut cmd);
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    let child = cmd.spawn().ok()?;
    let _tree = crate::proctree::Tree::attach(&child);
    let out = tokio::time::timeout(Duration::from_secs(15), child.wait_with_output())
        .await
        .ok()?
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let tok = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!tok.is_empty()).then_some(tok)
}

fn build_pi_quota(
    chatgpt: Option<Result<OpencodeUsageSlice>>,
    providers_label: Option<String>,
    has_any_auth: bool,
) -> Result<Value> {
    if let Some(res) = chatgpt {
        let slice = res?;
        if !slice.windows.is_empty() {
            return Ok(QuotaInfo {
                account: json!({
                    "plan": slice.plan.map(|s| json!(s)).unwrap_or(Value::Null),
                    "email": slice.identity.map(|s| json!(s)).unwrap_or(Value::Null),
                }),
                windows: slice.windows,
                note: None,
                note_detail: None,
            }
            .to_value());
        }
    }
    let (note, note_detail) = if has_any_auth {
        (
            Some("Connected via API key or third-party providers (no ChatGPT OAuth subscription quota)".to_string()),
            Some(ErrorDetail::new("quota.piApiKeyOnlyNote")),
        )
    } else {
        (
            Some("No Pi providers connected yet; open Account Manager to sign in or add an API key".to_string()),
            Some(ErrorDetail::new("quota.piNotConnected")),
        )
    };
    Ok(QuotaInfo {
        account: json!({
            "plan": providers_label.map(|s| json!(s)).unwrap_or(Value::Null),
            "email": Value::Null,
        }),
        windows: vec![],
        note,
        note_detail,
    }
    .to_value())
}

/// Probe Pi quota: when `~/.pi/agent/auth.json` holds an `openai-codex` OAuth credential,
/// query ChatGPT's subscription rate-limit windows; otherwise return a connected-providers summary note.
async fn pi_account(settings: &DaemonSettings) -> Result<Value> {
    let (creds, env_vars, providers_label, chatgpt_oauth) = tokio::task::spawn_blocking(|| {
        let auth = crate::provider_auth::pi_auth_path();
        let creds = crate::provider_auth::read_pi_credentials(&auth);
        let env_vars = crate::provider_auth::pi_detected_env_vars();
        let providers_label = crate::provider_auth::pi_tool_summary_from_file(&auth).1;
        let chatgpt_oauth = crate::provider_auth::read_pi_chatgpt_oauth(&auth);
        (creds, env_vars, providers_label, chatgpt_oauth)
    })
    .await?;

    let has_any_auth = !creds.is_empty() || !env_vars.is_empty();
    let chatgpt_res = if let Some((pid, mut oauth, expires)) = chatgpt_oauth {
        if expires > 0 && expires <= now_ms() + 60_000 {
            if let Some(refreshed) = refresh_pi_bearer_token(settings, &pid).await {
                oauth.access = refreshed;
            }
        }
        match tokio::task::spawn_blocking(move || fetch_chatgpt_wham_usage(&oauth)).await {
            Ok(res) => Some(res),
            Err(e) => Some(Err(anyhow!("ChatGPT quota task failed: {e}"))),
        }
    } else {
        None
    };
    build_pi_quota(chatgpt_res, providers_label, has_any_auth)
}

fn codebuddy_call(base: &str, path: &str, token: &str, ent_id: Option<&str>) -> Result<Value> {
    let url = format!("{base}{path}");
    let mut req = ureq::post(&url)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json")
        // copilot.tencent.com answers `User-Agent: ureq/...` with HTTP 403 / code 10085 (invalid request) and no quota body.
        .header("User-Agent", "codebuddy-code")
        .header("Authorization", &format!("Bearer {token}"));
    if let Some(eid) = ent_id.filter(|s| !s.is_empty()) {
        req = req.header("X-Enterprise-Id", eid);
    }
    // Read the JSON error body. A 403 from this gateway is not always an expired login.
    let mut resp = req
        .config()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(15)))
        .build()
        .send(&b"{}"[..])?;
    let status = resp.status().as_u16();
    let v: Value = serde_json::from_str(&resp.body_mut().read_to_string()?).map_err(|_| {
        AppError::i18n(
            "quota.backendInvalidQuotaData",
            "Backend did not return valid quota data",
        )
    })?;
    if status == 401 || (status == 403 && v["msg"].as_str().unwrap_or("").is_empty()) {
        bail!(AppError::unauthorized(
            "account.codebuddyLoginExpired",
            "Login expired; run codebuddy once to sign in again",
        ));
    }
    if !(200..300).contains(&status) || v["data"].is_null() {
        if let Some(msg) = v["msg"].as_str().filter(|s| !s.is_empty()) {
            bail!("{msg}");
        }
        bail!(AppError::i18n(
            "quota.backendNoQuotaData",
            "Backend returned no quota data",
        ));
    }
    Ok(v)
}

fn codebuddy_usage(user: &Value) -> Result<Value> {
    let token = user["accessToken"]
        .as_str()
        .or(user["token"].as_str())
        .filter(|t| !t.is_empty())
        .ok_or_else(|| {
            AppError::unauthorized(
                "account.codebuddyNotLoggedIn",
                "codebuddy is not signed in",
            )
        })?;
    let base = if user["authType"].as_str() == Some("external") {
        "https://www.codebuddy.ai"
    } else {
        "https://copilot.tencent.com"
    };
    let ent_id = user["enterpriseId"].as_str().filter(|s| !s.is_empty());
    let ent = ent_id
        .and_then(|eid| codebuddy_call(base, "/billing/meter/get-enterprise-user-usage", token, Some(eid)).ok())
        .unwrap_or(Value::Null);
    let summary = codebuddy_call(base, "/billing/meter/get-user-resource-summary", token, ent_id)?;
    Ok(codebuddy_quota(user, &summary, &ent))
}

fn codebuddy_quota(user: &Value, summary: &Value, ent: &Value) -> Value {
    let num = |v: &Value| v.as_f64().or_else(|| v.as_str().and_then(|s| s.parse().ok()));
    let mut windows: Vec<QuotaWindow> = vec![];
    let ed = &ent["data"];
    if ed.is_object() {
        let used = num(&ed["credit"]).unwrap_or(0.0);
        let limit = num(&ed["limitNum"]).unwrap_or(0.0);
        let reset = ed["cycleEndTime"]
            .as_str()
            .or(ed["cycleResetTime"].as_str())
            .map(|s| json!(s))
            .unwrap_or(Value::Null);
        if limit < 0.0 {
            let used_s = fmt_num(used);
            windows.push(QuotaWindow {
                label: "Enterprise Shared Quota".to_string(),
                label_key: Some("quota.enterpriseSharedQuota".to_string()),
                label_params: None,
                used_percent: Value::Null,
                resets_at: reset,
                detail: Some(format!("Used {used_s}, unlimited")),
                detail_i18n: Some(ErrorDetail::new("quota.usedUnlimited").param("used", used_s)),
            });
        } else if limit > 0.0 || used > 0.0 {
            let pct = (limit > 0.0).then(|| used / limit * 100.0);
            windows.push(QuotaWindow {
                label: "Enterprise Shared Quota".to_string(),
                label_key: Some("quota.enterpriseSharedQuota".to_string()),
                label_params: None,
                used_percent: json!(pct),
                resets_at: reset,
                detail: Some(format!("{} / {}", fmt_num(used), fmt_num(limit))),
                detail_i18n: None,
            });
        }
        let gift = &ed["exclusiveGift"];
        if gift["hasGift"].as_bool() == Some(true) {
            let g_used = num(&gift["usedCredits"]).unwrap_or(0.0);
            let g_total = num(&gift["totalCredits"]).unwrap_or(0.0);
            if g_total > 0.0 || g_used > 0.0 {
                let pct = (g_total > 0.0).then(|| g_used / g_total * 100.0);
                windows.push(QuotaWindow {
                    label: "Personal Bonus Credits".to_string(),
                    label_key: Some("quota.personalBonusCredits".to_string()),
                    label_params: None,
                    used_percent: json!(pct),
                    resets_at: gift["nextResetAt"].clone(),
                    detail: Some(format!("{} / {}", fmt_num(g_used), fmt_num(g_total))),
                    detail_i18n: None,
                });
            }
        }
    }
    let sd = &summary["data"];
    for g in sd["CreditGroups"].as_array().into_iter().flatten() {
        let total = num(&g["CycleTotalCapacity"]).unwrap_or(0.0);
        let used = num(&g["CycleUsedCapacity"]).unwrap_or(0.0);
        if total <= 0.0 && used <= 0.0 {
            continue;
        }
        let pct = (total > 0.0).then(|| used / total * 100.0);
        let (label, label_key) = match g["Name"].as_str().filter(|s| !s.is_empty()) {
            Some(name) => (name.to_string(), None),
            None => ("Credits".to_string(), Some("quota.credits".to_string())),
        };
        windows.push(QuotaWindow {
            label,
            label_key,
            label_params: None,
            used_percent: json!(pct),
            resets_at: Value::Null,
            detail: Some(format!("{} / {}", fmt_num(used), fmt_num(total))),
            detail_i18n: None,
        });
    }
    let email = user["userNickname"]
        .as_str()
        .or(user["userName"].as_str())
        .filter(|s| !s.is_empty());
    let plan = sd["SubscriptionPackageName"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| user["enterpriseName"].as_str().filter(|s| !s.is_empty()));
    let empty = windows.is_empty();
    QuotaInfo {
        account: json!({"email": email, "plan": plan}),
        windows,
        note: empty.then(|| "No available credit packs for this account".to_string()),
        note_detail: empty.then(|| ErrorDetail::new("quota.noAvailableCreditPacks")),
    }
    .to_value()
}

async fn run_with_env(
    tool: ToolKind,
    settings: &DaemonSettings,
    penv: &ProbeEnv,
    want_quota: bool,
) -> Result<Probe> {
    if want_quota && penv.auth_kind == Some(AccountAuthKind::ApiKey) {
        if tool == ToolKind::Cursor {
            if let Some(api_key) = penv.env.get("CURSOR_API_KEY").map(String::as_str).map(str::trim).filter(|s| !s.is_empty()) {
                let endpoint = cursor_api_endpoint(penv);
                return Ok(Probe {
                    quota: Some(cursor_api_key_account(api_key, &endpoint, &penv.identity).await?),
                    ..Default::default()
                });
            }
        }
        return Ok(Probe {
            quota: Some(api_key_quota(tool, penv)),
            ..Default::default()
        });
    }
    match tool {
        ToolKind::Claude => claude(settings, penv, want_quota).await,
        ToolKind::Codex => codex(settings, penv, want_quota).await,
        ToolKind::Kiro => {
            let mut p = acp(tool, settings, penv, want_quota).await?;
            if let Some(q) = p.quota.as_mut().filter(|q| q["account"]["email"].is_null()) {
                if let Some(email) = kiro_whoami_email(settings, penv).await {
                    q["account"]["email"] = json!(email);
                }
            }
            Ok(p)
        }
        ToolKind::Qoder if want_quota => Ok(Probe {
            quota: Some(qoder_account(settings, penv).await?),
            ..Default::default()
        }),
        ToolKind::Codebuddy if want_quota => Ok(Probe {
            quota: Some(codebuddy_account(settings).await?),
            ..Default::default()
        }),
        ToolKind::Qoder | ToolKind::Codebuddy => acp(tool, settings, penv, false).await,
        ToolKind::Cursor if want_quota => Ok(Probe {
            quota: Some(cursor_account(settings, penv).await?),
            ..Default::default()
        }),
        ToolKind::Cursor => acp(tool, settings, penv, false).await,
        ToolKind::Antigravity if want_quota => Ok(Probe {
            quota: Some(antigravity_account(settings, penv).await?),
            ..Default::default()
        }),
        ToolKind::Antigravity => acp(tool, settings, penv, false).await,
        ToolKind::Opencode if want_quota => Ok(Probe {
            quota: Some(opencode_account(settings).await?),
            ..Default::default()
        }),
        ToolKind::Opencode => acp(tool, settings, penv, false).await,
        ToolKind::Pi if want_quota => Ok(Probe {
            quota: Some(pi_account(settings).await?),
            ..Default::default()
        }),
        ToolKind::Pi => pi_models(settings, penv).await,
        ToolKind::Acp if want_quota => bail!(AppError::unsupported(
            "quota.toolUnsupported",
            "Custom ACP agents do not have a unified account quota",
        )),
        ToolKind::Acp => bail!(AppError::coded(
            error_codes::INVALID_PARAMS,
            "acp.agentRequired",
            "Custom ACP model probing requires an acpAgentId",
        )),
        ToolKind::Shell => bail!(AppError::unsupported(
            "quota.shellUnsupported",
            "Terminal sessions do not have models or quota",
        )),
        ToolKind::Files => bail!(AppError::unsupported(
            "quota.filesUnsupported",
            "Files sessions do not have models or quota",
        )),
        ToolKind::Browser => bail!(AppError::unsupported(
            "quota.browserUnsupported",
            "Browser sessions do not have models or quota",
        )),
    }
}

fn api_key_quota(tool: ToolKind, penv: &ProbeEnv) -> Value {
    json!({
        "tool": tool.as_str(),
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

fn quota_cache_key(tool: ToolKind, account_id: Option<&str>) -> String {
    match account_id {
        Some(id) => format!("{}:{id}", tool.as_str()),
        None => tool.as_str().to_string(),
    }
}

fn quota_file_path(base_dir: &Path, tool: ToolKind, account_id: &str) -> PathBuf {
    base_dir
        .join("accounts")
        .join(tool.as_str())
        .join(account_id)
        .join("quota.json")
}

/// Read the latest cached quota for an account (in-memory first, then persistent snapshot).
pub fn cached_quota(tool: ToolKind, account_id: &str, base_dir: &Path) -> Option<Value> {
    let key = quota_cache_key(tool, Some(account_id));
    if let Some((_, v)) = QUOTA_CACHE
        .lock()
        .unwrap()
        .as_ref()
        .and_then(|m| m.get(&key))
    {
        return Some(v.clone());
    }
    let raw = std::fs::read_to_string(quota_file_path(base_dir, tool, account_id)).ok()?;
    let v: Value = serde_json::from_str(&raw).ok()?;
    let at = v["fetchedAt"].as_i64().unwrap_or(0);
    QUOTA_CACHE
        .lock()
        .unwrap()
        .get_or_insert_with(HashMap::new)
        .insert(key, (at, v.clone()));
    Some(v)
}

pub fn clear_account_cache(tool: ToolKind, account_id: &str) {
    let key = quota_cache_key(tool, Some(account_id));
    if let Some(m) = QUOTA_CACHE.lock().unwrap().as_mut() {
        m.remove(&key);
    }
}

pub fn clear_tool_cache(tool: ToolKind) {
    let key = quota_cache_key(tool, None);
    if let Some(m) = QUOTA_CACHE.lock().unwrap().as_mut() {
        m.remove(&key);
    }
}

fn store_quota_cache(base_dir: &Path, tool: ToolKind, account_id: Option<&str>, v: &Value, at: i64) {
    let key = quota_cache_key(tool, account_id);
    QUOTA_CACHE
        .lock()
        .unwrap()
        .get_or_insert_with(HashMap::new)
        .insert(key, (at, v.clone()));
    if let Some(aid) = account_id {
        let p = quota_file_path(base_dir, tool, aid);
        if let Some(parent) = p.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(s) = serde_json::to_string_pretty(v) {
            let _ = std::fs::write(&p, s);
            crate::util::restrict_file(&p);
        }
    }
}

fn enrich_quota(mut v: Value, tool: ToolKind, penv: &ProbeEnv, at: i64) -> Value {
    if v["account"].is_null() {
        v["account"] = json!({});
    }
    if v["account"]["email"].is_null() {
        if let Some(e) = &penv.identity.email {
            v["account"]["email"] = json!(e);
        }
    }
    if v["account"]["plan"].is_null() {
        if let Some(p) = &penv.identity.plan {
            v["account"]["plan"] = json!(p);
        }
    }
    v["tool"] = json!(tool.as_str());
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

/// The tool's models from a short-lived process on `account`, already resolved by the caller (`Hub::model_account`)
/// so the answer is saved for the account it came from; `None` = the system login
pub async fn models(hub: &Arc<Hub>, tool: ToolKind, settings: &DaemonSettings, account: Option<&str>) -> Result<Vec<ModelOption>> {
    Ok(models_detailed(hub, tool, settings, account).await?.models)
}

/// Same as `models`, also returning which models had authoritative effort inspection (used by OpenCode
/// partial sweeps so unswept models keep their cached efforts).
pub async fn models_detailed(hub: &Arc<Hub>, tool: ToolKind, settings: &DaemonSettings, account: Option<&str>) -> Result<ModelsProbe> {
    let resolved = match account {
        Some(id) => Some(hub.accounts.resolve_exact(tool, id).ok_or_else(|| {
            AppError::coded(
                error_codes::NOT_FOUND,
                "account.notFound",
                format!("Account {id} not found"),
            )
            .param("id", id)
        })?),
        None => None,
    };
    let host_active = resolved.as_ref().filter(|r| r.isolation == AccountIsolation::HostActive).map(|r| r.id.clone());
    if let Some(res) = &resolved {
        // A system-wide account that isn't the active one has no credentials of its own here: the process would
        // read the active account's (and Cursor's cleanup below would put this one's snapshot on the host)
        if host_active.is_some() && hub.accounts.active_account_id(tool).as_deref() != Some(res.id.as_str()) {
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
        if tool == ToolKind::Cursor && res.auth_kind == AccountAuthKind::Oauth && !hub.has_running_host_session(ToolKind::Cursor) {
            hub.accounts.ensure_cursor_oauth_host_clean(&res.id)?;
        }
    }
    // The process reads the host's credentials whenever it likes: they must be this account's the whole time.
    // Every write of them bumps the epoch (also a switch away and back), and a sign-in may be writing them too
    let host_changed = |epoch: u64| {
        host_active.as_deref().is_some_and(|id| {
            hub.accounts.active_account_id(tool).as_deref() != Some(id)
                || hub.accounts.host_epoch(tool) != epoch
                || hub.logins.login_running(tool)
        })
    };
    let epoch = hub.accounts.host_epoch(tool);
    if host_changed(epoch) {
        bail!(AppError::busy(
            "account.hostBusyDuringModels",
            format!(
                "{} is switching accounts or signing in; try reading models again once finished",
                tool.as_str()
            ),
        )
        .param("tool", tool.as_str()));
    }
    let penv = resolved.as_ref().map(ProbeEnv::from_resolved).unwrap_or_default();
    let probe = run_with_env(tool, settings, &penv, false).await?;
    if host_changed(epoch) {
        bail!(AppError::busy(
            "account.hostChangedDuringModels",
            "Active account changed while loading the model list; result discarded, please retry",
        ));
    }
    Ok(ModelsProbe {
        models: probe.models,
        authoritative_efforts: probe.authoritative_efforts,
    })
}

/// Account quota: {tool, accountId?, accountLabel?, account:{email,plan}, windows:[{label,labelKey?,labelParams?,usedPercent,resetsAt,detail?,detailI18n?}], note?, noteDetail?, fetchedAt}
pub async fn quota(
    hub: &Arc<Hub>,
    tool: ToolKind,
    settings: &DaemonSettings,
    account_id: Option<&str>,
    refresh: bool,
) -> Result<Value> {
    let resolved = if let Some(aid) = account_id {
        Some(hub.accounts.resolve_exact(tool, aid).ok_or_else(|| {
            AppError::coded(
                error_codes::NOT_FOUND,
                "account.notFound",
                format!("Account {aid} not found"),
            )
            .param("id", aid)
        })?)
    } else {
        hub.accounts.resolve(tool, None)
    };
    let effective_id = resolved.as_ref().map(|r| r.id.clone());
    let key = quota_cache_key(tool, effective_id.as_deref());

    if !refresh {
        let cache = QUOTA_CACHE.lock().unwrap();
        if let Some((at, v)) = cache.as_ref().and_then(|m| m.get(&key)) {
            if now_ms() - at < QUOTA_TTL_MS {
                return Ok(v.clone());
            }
        }
    }

    let mut penv = resolved
        .as_ref()
        .map(ProbeEnv::from_resolved)
        .unwrap_or_default();
    if tool == ToolKind::Cursor && penv.auth_kind == Some(AccountAuthKind::Oauth) {
        if let Some(aid) = &penv.account_id {
            if !hub.accounts.has_clean_cursor_oauth_snapshot(aid) {
                bail!(AppError::unauthorized(
                    "account.cursorCredentialsAreApiKey",
                    "Saved credentials for this Cursor OAuth account are an API key instead of a web OAuth login; click Re-login in Account Manager to authorize",
                ));
            }
            penv.cursor_fallback_auth = hub.accounts.load_cursor_oauth_auth_bytes(aid);
            if hub.accounts.active_account_id(ToolKind::Cursor).as_deref() == Some(aid.as_str())
                && !hub.has_running_host_session(ToolKind::Cursor)
            {
                let _ = hub.accounts.ensure_cursor_oauth_host_clean(aid);
            }
        }
    }

    // Prevent touching host credentials passively if probing an inactive HostActive OAuth account without refresh.
    if let Some(res) = &resolved {
        let active_id = hub.accounts.active_account_id(tool);
        if res.isolation == AccountIsolation::HostActive
            && active_id.as_deref() != Some(res.id.as_str())
        {
            if let Some(mut cached) = cached_quota(tool, &res.id, hub.accounts.base_dir()) {
                cached["stale"] = json!(true);
                return Ok(cached);
            }
            return Ok(json!({
                "tool": tool.as_str(),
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
                    if now_ms() - at < QUOTA_TTL_MS {
                        return Ok(v.clone());
                    }
                }
            }
            let p = match run_with_env(tool, &settings, &penv, true).await {
                Ok(p) => p,
                Err(e) => {
                    let is_codex_expired = err_detail(&e)
                        .as_ref()
                        .is_some_and(|d| d.key == CODEX_LOGIN_EXPIRED_KEY)
                        || e.to_string() == CODEX_LOGIN_EXPIRED;
                    if let Some(aid) = effective_id.as_deref().filter(|_| is_codex_expired) {
                        hub.accounts.set_runtime_state_i18n(
                            tool,
                            aid,
                            AccountState::NeedsLogin,
                            Some(CODEX_LOGIN_EXPIRED.into()),
                            Some(ErrorDetail::new(CODEX_LOGIN_EXPIRED_KEY)),
                        );
                    }
                    return Err(e);
                }
            };
            if !p.models.is_empty() {
                hub.remember_models_for(tool, effective_id.as_deref(), &p.models);
            }
            let raw_v = p.quota.ok_or_else(|| {
                AppError::i18n(
                    "quota.toolNoQuotaReturned",
                    format!("{} did not return quota information", tool.as_str()),
                )
                .param("tool", tool.as_str())
            })?;
            let now = now_ms();
            let v = enrich_quota(raw_v, tool, &penv, now);
            store_quota_cache(hub.accounts.base_dir(), tool, effective_id.as_deref(), &v, now);
            if let Some(aid) = &effective_id {
                if v["error"].is_null() {
                    hub.accounts.set_runtime_state(tool, aid, AccountState::Ready, None);
                    hub.accounts.update_identity_if_missing(
                        tool,
                        aid,
                        v["account"]["email"].as_str(),
                        v["account"]["plan"].as_str(),
                    );
                }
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

/// Probe/collect quotas across all configured accounts (and native host defaults where unconfigured).
pub async fn quotas(
    hub: &Arc<Hub>,
    tool_filter: Option<ToolKind>,
    refresh: bool,
    refresh_inactive: bool,
) -> Result<Value> {
    let settings = hub.settings.read().unwrap().clone();
    let tools_list: Vec<ToolKind> = match tool_filter {
        Some(t) if t.supports_accounts() || t.supports_provider_auth() => vec![t],
        Some(_) => vec![],
        None => ToolKind::ALL
            .into_iter()
            .filter(|t| t.supports_accounts() || t.supports_provider_auth())
            .filter(|t| {
                crate::tools::resolve(*t, &settings).is_some()
                    || !hub.accounts.all_accounts_for_tool(*t).is_empty()
                    || (t.supports_provider_auth() && crate::provider_auth::tool_summary(*t).0 > 0)
            })
            .collect(),
    };

    let mut out_tools = Vec::new();
    for tool in tools_list {
        let cap = crate::accounts::AccountManager::capability(tool);
        let accounts = hub.accounts.all_accounts_for_tool(tool);
        let active_id = hub.accounts.active_account_id(tool);

        if accounts.is_empty() {
            let has_provider_creds =
                tool.supports_provider_auth() && crate::provider_auth::tool_summary(tool).0 > 0;
            let native_res = if crate::tools::resolve(tool, &settings).is_some() || has_provider_creds {
                Some(quota(hub, tool, &settings, None, refresh).await)
            } else {
                None
            };
            let (native_quota, error, error_detail) = match native_res {
                Some(Ok(q)) => (Some(q), None, None),
                Some(Err(e)) => (None, Some(e.to_string()), err_detail(&e)),
                None => (None, None, None),
            };
            let mut tool_entry = json!({
                "tool": tool.as_str(),
                "oauthIsolation": cap.oauth_isolation,
                "activeAccountId": Value::Null,
                "accounts": [],
                "nativeQuota": native_quota,
                "error": error,
            });
            if let Some(d) = error_detail {
                tool_entry["errorDetail"] = serde_json::to_value(d).unwrap_or(Value::Null);
            }
            out_tools.push(tool_entry);
            continue;
        }

        // Split accounts into concurrently probeable (Isolated / active HostActive / ApiKey)
        // vs inactive HostActive OAuth accounts.
        let mut results: BTreeMap<String, Value> = BTreeMap::new();
        let sem = Arc::new(Semaphore::new(4));
        let mut isolated_tasks = tokio::task::JoinSet::new();
        let mut inactive_host_ids = Vec::new();

        for acc in &accounts {
            let iso = crate::accounts::AccountManager::effective_isolation(tool, acc.auth_kind);
            let is_active = active_id.as_deref() == Some(acc.id.as_str())
                || (active_id.is_none() && accounts.first().map(|a| &a.id) == Some(&acc.id));

            if iso == AccountIsolation::HostActive && !is_active {
                if !refresh_inactive {
                    let cached = cached_quota(tool, &acc.id, hub.accounts.base_dir()).map(|mut q| {
                        let age = now_ms() - q["fetchedAt"].as_i64().unwrap_or(0);
                        if age >= QUOTA_TTL_MS {
                            q["stale"] = json!(true);
                        }
                        q
                    });
                    let q = cached.unwrap_or_else(|| {
                        json!({
                            "tool": tool.as_str(),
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
            let settings_c = settings.clone();
            let acc_c = acc.clone();
            let sem_c = sem.clone();
            isolated_tasks.spawn(async move {
                let _permit = sem_c.acquire_owned().await.ok();
                let res = quota(&hub_c, tool, &settings_c, Some(&acc_c.id), refresh).await;
                (acc_c, iso, is_active, res)
            });
        }

        while let Some(joined) = isolated_tasks.join_next().await {
            if let Ok((acc, iso, is_active, res)) = joined {
                let (q, err, err_det) = match res {
                    Ok(q) => (Some(q), None, None),
                    Err(e) => (
                        cached_quota(tool, &acc.id, hub.accounts.base_dir()),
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
            if hub.has_running_host_session(tool) {
                for acc in inactive_host_ids {
                    results.insert(
                        acc.id.clone(),
                        quota_account_entry(
                            &acc,
                            AccountIsolation::HostActive,
                            false,
                            cached_quota(tool, &acc.id, hub.accounts.base_dir()),
                            Some("Active session is running; skipped switch probe".to_string()),
                            Some(ErrorDetail::new("quota.activeSessionSkippedProbe")),
                        ),
                    );
                }
            } else {
                let orig_active = active_id.clone();
                let mut swapped = false;
                for acc in inactive_host_ids {
                    if hub.accounts.activate(tool, &acc.id).is_ok() {
                        swapped = true;
                        let res = quota(hub, tool, &settings, Some(&acc.id), true).await;
                        let (q, err, err_det) = match res {
                            Ok(q) => (Some(q), None, None),
                            Err(e) => (
                                cached_quota(tool, &acc.id, hub.accounts.base_dir()),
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
                                cached_quota(tool, &acc.id, hub.accounts.base_dir()),
                                Some("Failed to switch account credentials to probe quota".to_string()),
                                Some(ErrorDetail::new("quota.switchFailedToProbe")),
                            ),
                        );
                    }
                }
                if swapped {
                    if let Some(orig) = orig_active {
                        let _ = hub.accounts.activate(tool, &orig);
                    }
                }
            }
        }

        let ordered: Vec<Value> = accounts
            .iter()
            .filter_map(|a| results.remove(&a.id))
            .collect();
        out_tools.push(json!({
            "tool": tool.as_str(),
            "oauthIsolation": cap.oauth_isolation,
            "activeAccountId": active_id,
            "accounts": ordered,
            "nativeQuota": Value::Null,
        }));
    }

    Ok(json!({ "tools": out_tools }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Cut from `agy -p /usage --output-format json` (1.5.7 / 1.5.20)
    #[test]
    fn antigravity_quota_shape() {
        let usage = json!({"groups":[
            {"name":"Gemini Models","buckets":[
                {"id":"gemini-weekly","window":"weekly","remaining_fraction":0.9897445440292358,"reset_time":"2026-11-19T22:11:03Z"},
                {"id":"gemini-5h","window":"5h","remaining_fraction":0.9891058206558228,"reset_time":"2026-11-13T03:11:03Z"}]},
            {"name":"Claude and GPT models","buckets":[
                {"id":"3p-weekly","window":"weekly","remaining_fraction":1,"reset_time":"1970-01-01T00:00:00Z"},
                {"id":"3p-5h","window":"5h","remaining_fraction":0,"reset_time":"2026-11-13T03:16:47Z"}]}]});
        let q = antigravity_quota(&usage);
        assert_eq!(q["windows"][0]["label"], "Gemini Weekly");
        assert_eq!(q["windows"][0]["labelKey"], "quota.groupWeekly");
        assert_eq!(q["windows"][0]["labelParams"]["group"], "Gemini");
        assert_eq!(q["windows"][0]["usedPercent"], 1.0);
        assert_eq!(q["windows"][1]["label"], "Gemini 5-hour");
        assert_eq!(q["windows"][1]["labelKey"], "quota.groupFiveHour");
        assert_eq!(q["windows"][2]["label"], "Claude / GPT Weekly");
        assert_eq!(q["windows"][2]["usedPercent"], 0.0);
        assert!(q["windows"][2]["resetsAt"].is_null());
        assert_eq!(q["windows"][3]["label"], "Claude / GPT 5-hour");
        assert_eq!(q["windows"][3]["usedPercent"], 100.0);
        assert_eq!(q["windows"][3]["resetsAt"], "2026-11-13T03:16:47Z");
        assert!(q["note"].is_null());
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

        // Give t2 a chance to subscribe before releasing t1.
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
    fn cursor_quota_shape() {
        let usage = json!({"billingCycleEnd":"1794881855000","planUsage":{"includedSpend":807,"limit":2000,
            "autoPercentUsed":0,"apiPercentUsed":20.175,"totalPercentUsed":3.228},
            "spendLimitUsage":{"individualLimit":0,"limitType":"team"}});
        let plan = json!({"planInfo":{"planName":"Team"}});
        let q = cursor_quota(&usage, &plan, &json!({"hardLimit":5000}));
        assert_eq!(q["account"]["plan"], "Team");
        assert_eq!(q["windows"][0]["usedPercent"], 3.228);
        assert_eq!(q["windows"][0]["resetsAt"], 1794881855000i64);
        // Team account with a personal limit of 0: pay-as-you-go not enabled
        assert_eq!(q["windows"][3]["detail"], "Disabled");
        assert_eq!(q["windows"][3]["detailI18n"]["key"], "quota.disabled");
        let q = cursor_quota(&json!({"spendLimitUsage":{"individualUsed":1234}}), &plan, &json!({"hardLimit":50}));
        assert_eq!(q["windows"][0]["detail"], "$12.34 / $50.00");
    }

    #[test]
    fn quota_shapes() {
        let c = claude_quota(
            &json!({"email":"a@b","subscriptionType":"Claude Pro"}),
            &json!({"rate_limits_available":true,"rate_limits":{
                "five_hour":{"utilization":83,"resets_at":"2026-10-28T05:29:59Z"},
                "seven_day":{"utilization":54,"resets_at":"2026-11-01T07:59:59Z"},
                "seven_day_opus":null}}),
        );
        assert_eq!(c["windows"].as_array().unwrap().len(), 2);
        assert_eq!(c["windows"][0]["label"], "5-hour");
        assert_eq!(c["windows"][0]["labelKey"], "quota.fiveHour");
        assert!(c["note"].is_null());

        let x = codex_quota(
            &json!({"email":"a@b","planType":"plus"}),
            &json!({"primary":{"usedPercent":0,"windowDurationMins":300,"resetsAt":1793177589},
                    "secondary":{"usedPercent":63,"windowDurationMins":10080,"resetsAt":1793604850}}),
        );
        assert_eq!(x["windows"][1]["label"], "Weekly");
        assert_eq!(x["windows"][1]["labelKey"], "quota.weekly");
        assert_eq!(x["windows"][1]["resetsAt"], 1793604850000i64);

        let k = kiro_quota(&json!({"success":true,"data":{"planName":"KIRO PRO","billingCycleReset":"2026-11-01",
            "usageBreakdowns":[{"displayName":"Credits","used":987.76,"limit":1000.0,"percentage":98.776,"hasLimit":true}]}}));
        assert_eq!(k["windows"][0]["detail"], "987.76 / 1000");
        assert_eq!(k["account"]["plan"], "KIRO PRO");

        let q = qoder_quota(
            &json!({"email":"u@qoder.com","subscriptionType":"Pro"}),
            &json!({"usage":{"expiresAt":1794672000000i64,"userQuota":{"total":2000,"used":1096,"percentage":55},
                "addOnQuota":{"total":3100,"used":2200,"percentage":71},
                "dedicatedResourcePackages":[{"name":"act","total":1024,"used":415,"percentage":41,
                    "expiresAt":1793462339000i64,"available":true,
                    "displayLabels":[{"dimension":"title","valueI18n":{"en-US":"SOTA Dedicated Credits"}}]}]}}),
        );
        assert_eq!(q["account"]["plan"], "Pro");
        assert_eq!(q["windows"].as_array().unwrap().len(), 3);
        assert_eq!(q["windows"][0]["label"], "Plan Credits");
        assert_eq!(q["windows"][0]["labelKey"], "quota.planCredits");
        assert_eq!(q["windows"][0]["detail"], "1096 / 2000");
        assert_eq!(q["windows"][1]["label"], "Add-on Credits");
        assert_eq!(q["windows"][1]["labelKey"], "quota.addOnCredits");
        assert_eq!(q["windows"][2]["label"], "SOTA Dedicated Credits");

        let cb = codebuddy_quota(
            &json!({"userNickname":"Alice"}),
            &json!({"data":{"SubscriptionPackageName":"Trial","CreditGroups":[
                {"Name":"Plan Base Credits","CycleTotalCapacity":"500","CycleUsedCapacity":"500"},
                {"Name":"Purchased Credits","CycleTotalCapacity":"0","CycleUsedCapacity":"0"},
                {"Name":"Platform Bonus Credits","CycleTotalCapacity":"4800","CycleUsedCapacity":"2561.73"}
            ]}}),
            &Value::Null,
        );
        assert_eq!(cb["account"]["email"], "Alice");
        assert_eq!(cb["account"]["plan"], "Trial");
        assert_eq!(cb["windows"].as_array().unwrap().len(), 2);
        assert_eq!(cb["windows"][0]["detail"], "500 / 500");
        assert_eq!(cb["windows"][1]["detail"], "2561.73 / 4800");
    }

    #[test]
    fn cursor_auth_helpers_detect_api_key_and_endpoint() {
        assert_eq!(
            cursor_auth_api_key(br#"{"accessToken":"t","apiKey":"key_abc"}"#).as_deref(),
            Some("key_abc")
        );
        assert_eq!(
            cursor_auth_api_key(br#"{"accessToken":"t"}"#),
            None
        );
        assert_eq!(
            cursor_token_from_bytes(br#"{"accessToken":"tok_1"}"#).unwrap(),
            "tok_1"
        );
        let mut penv = ProbeEnv::default();
        penv.env
            .insert("CURSOR_API_ENDPOINT".into(), "https://custom.cursor.example/".into());
        assert_eq!(cursor_api_endpoint(&penv), "https://custom.cursor.example");
    }

    #[test]
    fn codex_skills_rpc_handles_result_not_found_and_errors() {
        let ok = json!({
            "id": 3,
            "result": {
                "data": [{
                    "cwd": "/repo",
                    "skills": [{"name": "lint", "description": "Lint code", "path": "/repo/.agents/skills/lint/SKILL.md", "scope": "repo", "enabled": true}]
                }]
            }
        });
        let parsed = parse_codex_skills_rpc(&ok, "/repo").unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].name, "lint");

        let unsupported = json!({"id": 3, "error": {"code": -32601, "message": "Method not found"}});
        assert!(parse_codex_skills_rpc(&unsupported, "/repo").unwrap().is_empty());

        let transient = json!({"id": 3, "error": {"code": -32000, "message": "temporary timeout"}});
        let err = parse_codex_skills_rpc(&transient, "/repo").unwrap_err();
        assert!(err.to_string().contains("temporary timeout"));
    }

    #[test]
    fn kiro_v3_quota_uses_account_get_usage_without_creating_session() {
        let mut st = AcpProbe::new(ToolKind::Kiro, "/tmp/probe".into(), true, None);
        let Step::Send(msgs) = st.on_message(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "protocolVersion": 1,
                "agentCapabilities": {
                    "sessionCapabilities": {"delete": {}},
                    "_meta": {"kiro": {"extensionMethods": ["_kiro/session/delete"]}}
                }
            }
        })) else {
            panic!("expected _kiro/account/getUsage request");
        };
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0]["id"], 5);
        assert_eq!(msgs[0]["method"], "_kiro/account/getUsage");

        let step = st.on_message(&json!({
            "jsonrpc": "2.0",
            "id": 5,
            "result": {
                "success": true,
                "message": "Plan: KIRO PRO | 1 usage breakdowns",
                "data": {
                    "planName": "KIRO PRO",
                    "billingCycleReset": "2027-01-01",
                    "usageBreakdowns": [{
                        "displayName": "Credits",
                        "used": 121.47,
                        "limit": 1000,
                        "percentage": 12,
                        "hasLimit": true
                    }]
                }
            }
        }));
        assert!(matches!(step, Step::Done));
        assert!(st.error.is_none());
        let q = st.out.quota.expect("quota");
        assert_eq!(q["account"]["plan"], "KIRO PRO");
        assert_eq!(q["windows"][0]["detail"], "121.47 / 1000");
        assert_eq!(q["windows"][0]["usedPercent"], 12);
        assert_eq!(q["windows"][0]["resetsAt"], "2027-01-01");
    }

    #[test]
    fn kiro_v2_quota_uses_commands_execute_and_falls_back_to_v3_when_unclassified() {
        // Pure v2 path
        let mut st = AcpProbe::new(ToolKind::Kiro, "/tmp/probe".into(), true, None);
        let Step::Send(msgs) = st.on_message(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {"protocolVersion": 1, "agentCapabilities": {}}
        })) else {
            panic!("expected session/new");
        };
        assert_eq!(msgs[0]["method"], "session/new");

        let Step::Send(msgs) = st.on_message(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "result": {"sessionId": "sid-v2", "models": {"availableModels": [{"modelId": "auto"}]}}
        })) else {
            panic!("expected _kiro.dev/commands/execute");
        };
        assert_eq!(msgs[0]["method"], "_kiro.dev/commands/execute");
        assert_eq!(msgs[0]["params"]["sessionId"], "sid-v2");

        // Simulate v3 engine where _meta.kiro wasn't advertised: PersistenceClassification error triggers v3 fallback
        let Step::Send(msgs) = st.on_message(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "error": {
                "code": -32603,
                "message": "Internal error",
                "data": {"details": "[PersistenceClassification] Ext method \"_kiro.dev/commands/execute\" has no persistence classification."}
            }
        })) else {
            panic!("expected fallback to _kiro/account/getUsage");
        };
        assert_eq!(msgs[0]["id"], 5);
        assert_eq!(msgs[0]["method"], "_kiro/account/getUsage");

        let Step::Send(msgs) = st.on_message(&json!({
            "jsonrpc": "2.0",
            "id": 5,
            "result": {
                "success": true,
                "data": {
                    "planName": "KIRO PRO",
                    "billingCycleReset": "Unknown",
                    "usageBreakdowns": [{"displayName": "Credits", "used": 10, "limit": 100, "percentage": 10, "hasLimit": true}]
                }
            }
        })) else {
            panic!("expected _kiro/session/delete cleanup after v2->v3 fallback");
        };
        assert_eq!(msgs[0]["id"], 4);
        assert_eq!(msgs[0]["method"], "_kiro/session/delete");
        assert_eq!(msgs[0]["params"]["sessionId"], "sid-v2");
        assert!(matches!(st.on_message(&json!({"jsonrpc": "2.0", "id": 4, "result": {"success": true}})), Step::Done));
        let q = st.out.quota.expect("quota");
        assert_eq!(q["windows"][0]["detail"], "10 / 100");
        assert!(q["windows"][0]["resetsAt"].is_null());

        // Same v2->v3 fallback also cleans up the temporary session when `_kiro/account/getUsage` returns an RPC error
        let mut st_err = AcpProbe::new(ToolKind::Kiro, "/tmp/probe".into(), true, None);
        let _ = st_err.on_message(&json!({"jsonrpc": "2.0", "id": 1, "result": {"agentCapabilities": {}}}));
        let _ = st_err.on_message(&json!({"jsonrpc": "2.0", "id": 2, "result": {"sessionId": "sid-v2-err"}}));
        let _ = st_err.on_message(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "error": {"code": -32603, "message": "Internal error", "data": {"details": "[PersistenceClassification] unknown"}}
        }));
        let Step::Send(msgs) = st_err.on_message(&json!({
            "jsonrpc": "2.0",
            "id": 5,
            "error": {"code": -32000, "message": "Token expired", "data": {"details": "", "message": "   "}}
        })) else {
            panic!("expected _kiro/session/delete cleanup after v2->v3 fallback error");
        };
        assert_eq!(msgs[0]["method"], "_kiro/session/delete");
        assert_eq!(msgs[0]["params"]["sessionId"], "sid-v2-err");
        assert_eq!(st_err.error.as_deref(), Some("Token expired"));
        assert!(matches!(st_err.on_message(&json!({"jsonrpc": "2.0", "id": 4, "result": {"success": true}})), Step::Done));
    }

    #[test]
    fn kiro_v3_fallback_to_v2_and_cleanup_on_models_and_errors() {
        // v3 falls back to v2 on -32601 and deletes the temporary probe session
        let mut st = AcpProbe::new(ToolKind::Kiro, "/tmp/probe".into(), true, None);
        let _ = st.on_message(&json!({"jsonrpc": "2.0", "id": 1, "result": {"agentCapabilities": {"_meta": {"kiro": {}}}}}));
        let Step::Send(msgs) = st.on_message(&json!({
            "jsonrpc": "2.0",
            "id": 5,
            "error": {"code": -32601, "message": "Method not found"}
        })) else {
            panic!("expected fallback session/new");
        };
        assert_eq!(msgs[0]["method"], "session/new");
        let Step::Send(msgs) = st.on_message(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "result": {"sessionId": "sess_tmp"}
        })) else {
            panic!("expected v2 execute");
        };
        assert_eq!(msgs[0]["method"], "_kiro.dev/commands/execute");
        let Step::Send(msgs) = st.on_message(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "result": {"success": true, "message": "Your plan is managed by admin"}
        })) else {
            panic!("expected _kiro/session/delete cleanup");
        };
        assert_eq!(msgs[0]["method"], "_kiro/session/delete");
        assert_eq!(msgs[0]["params"]["sessionId"], "sess_tmp");
        assert!(matches!(st.on_message(&json!({"jsonrpc": "2.0", "id": 4, "result": {"success": true}})), Step::Done));
        assert!(st.error.is_none());
        assert_eq!(st.out.quota.unwrap()["note"], "Your plan is managed by admin");

        // Unauthenticated error on session/new surfaces error instead of empty quota
        let mut unauth = AcpProbe::new(ToolKind::Kiro, "/tmp/probe".into(), true, None);
        let _ = unauth.on_message(&json!({"jsonrpc": "2.0", "id": 1, "result": {"agentCapabilities": {}}}));
        let step = unauth.on_message(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "error": {"code": -32000, "message": "Authentication required. Not logged in."}
        }));
        assert!(matches!(step, Step::Done));
        assert!(unauth.error.as_deref().unwrap().contains("Authentication required"));

        // Explicit success: false with no data surfaces error instead of caching empty quota
        let mut fail = AcpProbe::new(ToolKind::Kiro, "/tmp/probe".into(), true, None);
        let _ = fail.on_message(&json!({"jsonrpc": "2.0", "id": 1, "result": {"agentCapabilities": {"_meta": {"kiro": {}}}}}));
        let step = fail.on_message(&json!({
            "jsonrpc": "2.0",
            "id": 5,
            "result": {"success": false, "message": "Failed to retrieve usage information: token expired"}
        }));
        assert!(matches!(step, Step::Done));
        assert!(fail.out.quota.is_none());
        assert!(fail.error.as_deref().unwrap().contains("token expired"));

        // Models-only probe on Kiro v3 parses configOptions models and deletes the temporary session
        let mut models_probe = AcpProbe::new(ToolKind::Kiro, "/tmp/probe".into(), false, None);
        let Step::Send(msgs) = models_probe.on_message(&json!({"jsonrpc": "2.0", "id": 1, "result": {"agentCapabilities": {"_meta": {"kiro": {}}}}})) else {
            panic!("expected session/new for models");
        };
        assert_eq!(msgs[0]["method"], "session/new");
        let Step::Send(msgs) = models_probe.on_message(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "result": {
                "sessionId": "sess_models",
                "configOptions": [{
                    "id": "model",
                    "options": [{"value": "claude-opus-5.5", "name": "claude-opus-5.5"}]
                }]
            }
        })) else {
            panic!("expected _kiro/session/delete after models probe");
        };
        assert_eq!(msgs[0]["method"], "_kiro/session/delete");
        assert_eq!(models_probe.out.models.len(), 1);
        assert_eq!(models_probe.out.models[0].id, "claude-opus-5.5");

        // Unknown planName normalizes to null
        let unk = kiro_quota(&json!({"success": true, "data": {"planName": "Unknown", "billingCycleReset": "Unknown", "usageBreakdowns": []}}));
        assert!(unk["account"]["plan"].is_null());
    }

    #[test]
    fn opencode_acp_probe_sweeps_per_model_efforts_and_handles_v1_fallback() {
        let mut st = AcpProbe::new(ToolKind::Opencode, "/tmp/probe".into(), false, None);
        let Step::Send(msgs) = st.on_message(&json!({"jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": 1}})) else {
            panic!("expected session/new");
        };
        assert_eq!(msgs[0]["method"], "session/new");

        // session/new returns 3 models with `hydrogen` active and offering low/medium/high/xhigh/default
        let Step::Send(msgs) = st.on_message(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "result": {
                "sessionId": "ses_oc_1",
                "configOptions": [
                    {
                        "id": "model",
                        "category": "model",
                        "currentValue": "google-ai-plan/gemini-4-hydrogen",
                        "options": [
                            {"value": "google-ai-plan/gemini-3.5-flash-lite", "name": "Flash-Lite"},
                            {"value": "google-ai-plan/gemini-4-hydrogen", "name": "Hydrogen"},
                            {"value": "opencode/big-pickle", "name": "Big Pickle"}
                        ]
                    },
                    {
                        "id": "effort",
                        "category": "thought_level",
                        "currentValue": "default",
                        "options": [
                            {"value": "low", "name": "Low"},
                            {"value": "medium", "name": "Medium"},
                            {"value": "high", "name": "High"},
                            {"value": "xhigh", "name": "Xhigh"},
                            {"value": "default", "name": "Default"}
                        ]
                    }
                ]
            }
        })) else {
            panic!("expected first per-model set_config_option");
        };
        // Default/active model promoted to index 0 with `"default"` stripped from `efforts`
        assert_eq!(st.out.models[0].id, "google-ai-plan/gemini-4-hydrogen");
        assert_eq!(st.out.models[0].efforts, vec!["low", "medium", "high", "xhigh"]);
        assert_eq!(msgs[0]["method"], "session/set_config_option");
        assert_eq!(msgs[0]["params"]["configId"], "model");
        assert_eq!(msgs[0]["params"]["value"], "google-ai-plan/gemini-3.5-flash-lite");
        let req1 = msgs[0]["id"].as_u64().unwrap();

        // First swept model reports minimal/low/medium/high/default -> proceeds to big-pickle
        let Step::Send(msgs) = st.on_message(&json!({
            "jsonrpc": "2.0",
            "id": req1,
            "result": {
                "configOptions": [
                    {"id": "model", "category": "model", "currentValue": "google-ai-plan/gemini-3.5-flash-lite", "options": []},
                    {
                        "id": "effort",
                        "category": "thought_level",
                        "currentValue": "default",
                        "options": [
                            {"value": "minimal", "name": "Minimal"},
                            {"value": "low", "name": "Low"},
                            {"value": "medium", "name": "Medium"},
                            {"value": "high", "name": "High"},
                            {"value": "default", "name": "Default"}
                        ]
                    }
                ]
            }
        })) else {
            panic!("expected second per-model set_config_option");
        };
        assert_eq!(msgs[0]["params"]["value"], "opencode/big-pickle");
        let req2 = msgs[0]["id"].as_u64().unwrap();

        // Second swept model omits `effort` -> ends sweep and deletes temporary probe session
        let Step::Send(msgs) = st.on_message(&json!({
            "jsonrpc": "2.0",
            "id": req2,
            "result": {
                "configOptions": [
                    {"id": "model", "category": "model", "currentValue": "opencode/big-pickle", "options": []}
                ]
            }
        })) else {
            panic!("expected session/delete after sweep");
        };
        assert_eq!(msgs[0]["method"], "session/delete");
        assert_eq!(msgs[0]["params"]["sessionId"], "ses_oc_1");
        assert!(matches!(st.on_message(&json!({"jsonrpc": "2.0", "id": 4, "result": {}})), Step::Done));
        assert_eq!(st.out.models[1].id, "google-ai-plan/gemini-3.5-flash-lite");
        assert_eq!(st.out.models[1].efforts, vec!["minimal", "low", "medium", "high"]);
        assert_eq!(st.out.models[2].id, "opencode/big-pickle");
        assert!(st.out.models[2].efforts.is_empty());
        let complete = ModelsProbe {
            models: st.out.models.clone(),
            authoritative_efforts: st.out.authoritative_efforts.clone(),
        };
        assert!(complete.efforts_complete(), "all 3 models were inspected");

        // Older OpenCode returning -32601 on set_config_option aborts sweep immediately and marks only m1 inspected
        let mut v1 = AcpProbe::new(ToolKind::Opencode, "/tmp/probe".into(), false, None);
        let _ = v1.on_message(&json!({"jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": 1}}));
        let Step::Send(msgs) = v1.on_message(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "result": {
                "sessionId": "ses_oc_v1",
                "configOptions": [{
                    "id": "model",
                    "currentValue": "m1",
                    "options": [{"value": "m1", "name": "M1"}, {"value": "m2", "name": "M2"}, {"value": "m3", "name": "M3"}]
                }]
            }
        })) else {
            panic!("expected sweep request");
        };
        let req_v1 = msgs[0]["id"].as_u64().unwrap();
        let Step::Send(msgs) = v1.on_message(&json!({
            "jsonrpc": "2.0",
            "id": req_v1,
            "error": {"code": -32601, "message": "Method not found"}
        })) else {
            panic!("expected session/delete after -32601");
        };
        assert_eq!(msgs[0]["method"], "session/delete");
        assert!(v1.opencode_sweep.is_empty());
        let partial_v1 = ModelsProbe {
            models: v1.out.models.clone(),
            authoritative_efforts: v1.out.authoritative_efforts.clone(),
        };
        assert!(!partial_v1.efforts_complete());
        assert_eq!(
            partial_v1.authoritative_efforts.unwrap(),
            HashSet::from(["m1".to_string()])
        );

        // Per-model RPC error and expired budget leave unswept models out of authoritative_efforts
        let mut partial = AcpProbe::new(ToolKind::Opencode, "/tmp/probe".into(), false, None);
        let _ = partial.on_message(&json!({"jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": 1}}));
        let Step::Send(msgs) = partial.on_message(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "result": {
                "sessionId": "ses_oc_partial",
                "configOptions": [{
                    "id": "model",
                    "currentValue": "m1",
                    "options": [{"value": "m1", "name": "M1"}, {"value": "m2", "name": "M2"}, {"value": "m3", "name": "M3"}]
                }]
            }
        })) else {
            panic!("expected first sweep");
        };
        let req_m2 = msgs[0]["id"].as_u64().unwrap();
        // Force deadline expired before m3 so m2 errors and m3 is skipped
        partial.opencode_deadline = Some(Instant::now() - Duration::from_secs(1));
        let Step::Send(msgs) = partial.on_message(&json!({
            "jsonrpc": "2.0",
            "id": req_m2,
            "error": {"code": -32602, "message": "temporary model error"}
        })) else {
            panic!("expected session/delete after budget expired");
        };
        assert_eq!(msgs[0]["method"], "session/delete");
        let probe_res = ModelsProbe {
            models: partial.out.models.clone(),
            authoritative_efforts: partial.out.authoritative_efforts.clone(),
        };
        assert!(!probe_res.efforts_complete());
        assert_eq!(
            probe_res.authoritative_efforts.unwrap(),
            HashSet::from(["m1".to_string()])
        );
    }

    #[test]
    fn opencode_usage_limits_parses_go_and_budgets() {
        let data = json!({
            "workspace": {
                "id": "wrk_123",
                "name": "Acme Workspace",
                "usageURL": "https://opencode.ai/workspace/wrk_123/usage"
            },
            "go": {
                "rolling": { "percent": 42.34, "limited": false, "resetsAt": 1796990000000_i64 },
                "weekly": { "percent": 18.0, "limited": false, "resetsAt": 1797500000000_i64 },
                "monthly": { "percent": 65.5, "limited": false, "resetsAt": 1799000000000_i64 }
            },
            "budgets": [
                {
                    "id": "bdg_1",
                    "limit": 100.0,
                    "spent": 23.45,
                    "scope": "combined",
                    "per": "set",
                    "coverage": "all",
                    "models": [],
                    "vendors": [],
                    "picked": true,
                    "shared": false,
                    "resetsAt": 1799000000000_i64
                },
                {
                    "id": "bdg_2",
                    "limit": 50.0,
                    "spent": 12.5,
                    "scope": "combined",
                    "per": "model",
                    "coverage": "models",
                    "models": [{"providerID": "anthropic", "modelID": "claude-sonnet-4-6", "name": "Claude Sonnet"}],
                    "vendors": ["anthropic"],
                    "picked": true,
                    "shared": false,
                    "resetsAt": 1799000000000_i64
                }
            ]
        });
        let slice = parse_opencode_usage_limits(&data);
        assert_eq!(slice.plan.as_deref(), Some("OpenCode Go"));
        assert_eq!(slice.identity.as_deref(), Some("Acme Workspace"));
        assert_eq!(slice.windows.len(), 5);
        assert_eq!(slice.windows[0].label_key.as_deref(), Some("quota.opencodeGoRolling"));
        assert_eq!(slice.windows[0].used_percent, json!(42.3));
        assert_eq!(slice.windows[0].resets_at, json!(1796990000000_i64));
        assert_eq!(slice.windows[1].label_key.as_deref(), Some("quota.opencodeGoWeekly"));
        assert_eq!(slice.windows[2].label_key.as_deref(), Some("quota.opencodeGoMonthly"));
        assert_eq!(slice.windows[3].label_key.as_deref(), Some("quota.opencodeBudgetAll"));
        assert_eq!(slice.windows[3].detail.as_deref(), Some("$23.45 / $100.00"));
        assert_eq!(slice.windows[3].used_percent, json!(23.5));
        assert_eq!(slice.windows[4].label_key.as_deref(), Some("quota.opencodeBudgetScope"));
        assert_eq!(
            slice.windows[4].label_params.as_ref().unwrap()["scope"],
            json!("Claude Sonnet")
        );
        assert_eq!(slice.windows[4].detail.as_deref(), Some("$12.50 / $50.00"));
    }

    #[test]
    fn opencode_chatgpt_wham_usage_and_merge() {
        use base64::Engine;
        let payload = json!({
            "https://api.openai.com/auth": { "chatgpt_account_id": "acct_xyz" },
            "https://api.openai.com/profile": { "email": "dev@example.com" }
        });
        let jwt = format!(
            "eyJhbGciOiJub25lIn0.{}.sig",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload.to_string())
        );
        let (acct, email) = decode_jwt_chatgpt_claims(&jwt);
        assert_eq!(acct.as_deref(), Some("acct_xyz"));
        assert_eq!(email.as_deref(), Some("dev@example.com"));

        let wham = json!({
            "plan_type": "plus",
            "rate_limit": {
                "primary_window": {
                    "used_percent": 27.5,
                    "limit_window_seconds": 18000,
                    "reset_at": 1796990000_i64
                },
                "secondary_window": {
                    "used_percent": 61,
                    "limit_window_seconds": 604800,
                    "reset_at": 1797500000_i64
                }
            }
        });
        let cg = parse_chatgpt_wham_usage(&wham, email.as_deref());
        assert_eq!(cg.plan.as_deref(), Some("ChatGPT Plus"));
        assert_eq!(cg.identity.as_deref(), Some("dev@example.com"));
        assert_eq!(cg.windows.len(), 2);
        assert_eq!(cg.windows[0].label_key.as_deref(), Some("quota.groupFiveHour"));
        assert_eq!(cg.windows[0].label_params.as_ref().unwrap()["group"], json!("ChatGPT"));
        assert_eq!(cg.windows[0].resets_at, json!(1796990000000_i64));
        assert_eq!(cg.windows[1].label_key.as_deref(), Some("quota.groupWeekly"));

        // Merge with OpenCode Go
        let go = parse_opencode_usage_limits(&json!({
            "workspace": { "id": "w1", "name": "My WS", "usageURL": "https://opencode.ai" },
            "go": {
                "rolling": { "percent": 10, "limited": false, "resetsAt": 1796990000000_i64 },
                "weekly": { "percent": 20, "limited": false, "resetsAt": 1797500000000_i64 },
                "monthly": { "percent": 30, "limited": false, "resetsAt": 1799000000000_i64 }
            },
            "budgets": []
        }));
        let merged =
            build_opencode_quota(Some(Ok(go)), Some(Ok(cg)), Some("OpenCode, OpenAI".into()), true).unwrap();
        assert_eq!(merged["windows"].as_array().unwrap().len(), 5);
        assert_eq!(merged["account"]["plan"], json!("OpenCode Go · ChatGPT Plus"));
        assert_eq!(merged["account"]["email"], json!("My WS · dev@example.com"));
        assert!(merged["note"].is_null());

        // Partial success + secondary source failure preserves windows and surfaces error note
        let go_again = parse_opencode_usage_limits(&json!({
            "workspace": { "id": "w1", "name": "My WS", "usageURL": "https://opencode.ai" },
            "go": {
                "rolling": { "percent": 10, "limited": false, "resetsAt": 1796990000000_i64 }
            },
            "budgets": []
        }));
        let partial = build_opencode_quota(
            Some(Ok(go_again)),
            Some(Err(anyhow!("ChatGPT login expired"))),
            Some("OpenCode, OpenAI".into()),
            true,
        )
        .unwrap();
        assert_eq!(partial["windows"].as_array().unwrap().len(), 1);
        assert_eq!(partial["noteDetail"]["key"], json!("quota.usageReadFailed"));

        // Total failure returns Err so probe::quota does not cache transient errors
        assert!(build_opencode_quota(
            Some(Err(anyhow!("network timeout"))),
            None,
            Some("OpenCode".into()),
            true,
        )
        .is_err());

        // Fallback notes when no subscription quota windows are present and no errors occurred
        let api_only = build_opencode_quota(None, None, Some("OpenAI, Anthropic".into()), true).unwrap();
        assert_eq!(api_only["windows"].as_array().unwrap().len(), 0);
        assert_eq!(api_only["account"]["plan"], json!("OpenAI, Anthropic"));
        assert_eq!(api_only["noteDetail"]["key"], json!("quota.opencodeApiKeyOnlyNote"));

        let empty = build_opencode_quota(None, None, None, false).unwrap();
        assert_eq!(empty["noteDetail"]["key"], json!("quota.opencodeNotConnected"));
    }

    #[test]
    fn pi_quota_handles_chatgpt_oauth_errors_and_fallbacks() {
        let cg = parse_chatgpt_wham_usage(
            &json!({
                "plan_type": "pro",
                "email": "pi@example.com",
                "rate_limit": {
                    "primary_window": { "used_percent": 15, "limit_window_seconds": 18000, "reset_at": 1796990000_i64 },
                    "secondary_window": { "used_percent": 40, "limit_window_seconds": 604800, "reset_at": 1797500000_i64 }
                }
            }),
            None,
        );
        let ok_q = build_pi_quota(Some(Ok(cg)), Some("OpenAI Codex (ChatGPT)".into()), true).unwrap();
        assert_eq!(ok_q["windows"].as_array().unwrap().len(), 2);
        assert_eq!(ok_q["account"]["plan"], json!("ChatGPT Pro"));
        assert_eq!(ok_q["account"]["email"], json!("pi@example.com"));
        assert!(ok_q["note"].is_null());

        assert!(build_pi_quota(Some(Err(anyhow!("401 unauthorized"))), Some("OpenAI".into()), true).is_err());

        let api_only = build_pi_quota(None, Some("Anthropic, DeepSeek".into()), true).unwrap();
        assert_eq!(api_only["windows"].as_array().unwrap().len(), 0);
        assert_eq!(api_only["account"]["plan"], json!("Anthropic, DeepSeek"));
        assert_eq!(api_only["noteDetail"]["key"], json!("quota.piApiKeyOnlyNote"));

        let empty = build_pi_quota(None, None, false).unwrap();
        assert_eq!(empty["noteDetail"]["key"], json!("quota.piNotConnected"));
    }
}

/// Check an API key profile against its endpoint's models list; returns how many models it lists.
/// Claude: `/v1/models` (x-api-key, or Bearer for an auth token); Codex: OpenAI-style `/models` (Bearer);
/// Antigravity: Gemini `/v1beta/models` (x-goog-api-key). Other tools have no endpoint we can check.
pub fn test_api_key(tool: ToolKind, cfg: &ApiKeyConfig) -> Result<usize> {
    let key = cfg.api_key.trim();
    let token = cfg.auth_token.trim();
    if key.is_empty() && token.is_empty() {
        bail!(AppError::coded(
            error_codes::INVALID_PARAMS,
            "account.apiKeyRequired",
            "API key is required",
        ));
    }
    let base = cfg.base_url.trim().trim_end_matches('/');
    let with_v1 = |default: &str| {
        let b = if base.is_empty() { default } else { base };
        if b.ends_with("/v1") { format!("{b}/models") } else { format!("{b}/v1/models") }
    };
    let req = match tool {
        ToolKind::Claude => {
            let r = ureq::get(&with_v1("https://api.anthropic.com")).header("anthropic-version", "2023-06-01");
            if key.is_empty() { r.header("Authorization", &format!("Bearer {token}")) } else { r.header("x-api-key", key) }
        }
        ToolKind::Codex => {
            let b = if base.is_empty() { "https://api.openai.com/v1" } else { base };
            ureq::get(&format!("{b}/models")).header("Authorization", &format!("Bearer {}", if key.is_empty() { token } else { key }))
        }
        ToolKind::Antigravity => {
            let b = if base.is_empty() { "https://generativelanguage.googleapis.com" } else { base };
            ureq::get(&format!("{b}/v1beta/models")).header("x-goog-api-key", key)
        }
        _ => bail!(AppError::unsupported(
            "account.testConnectionUnsupported",
            format!("Connection testing is not supported for {}", tool.as_str()),
        )
        .param("tool", tool.as_str())),
    };
    let resp = req.config().timeout_global(Some(Duration::from_secs(15))).build().call();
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
    let n = v["data"].as_array().or_else(|| v["models"].as_array()).map(|a| a.len());
    n.ok_or_else(|| {
        AppError::i18n(
            "account.apiInvalidModelsResponse",
            "Endpoint did not return a valid model list",
        )
        .into()
    })
}
