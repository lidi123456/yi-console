//! Ephemeral interactive authentication sessions (`connectors.auth`) for managed YCP connectors.
//!
//! Spawns `<cmd> --auth` as a single daemon-supervised subprocess using newline-delimited JSON on
//! stdout/stdin. Supports QR code login (text URI or raster PNG/JPEG/WebP data URL), OAuth Device
//! Code flows, WebSocket-bound QR logins, multi-step 2FA/workspace selection prompts, and existing
//! connector re-authentication.
//!
//! Security invariants:
//! - Never executes arbitrary `command`/`cwd` supplied in the RPC request; trusts ONLY locally
//!   discovered manifests (new connectors) or persisted DB rows (existing connectors).
//! - Sensitive `configPatch` values stay strictly in daemon memory under `authSessionId` and are
//!   never returned to the UI; `connectors.test` merges read-only while `connectors.create` and
//!   `connectors.update` consume the session only after DB persistence succeeds.
//! - Subprocess stdout lines are never logged in plaintext so credentials cannot leak into logs.

use super::helpers::{merge_redacted_config, now_ms, short_id};
use super::Engine;
use crate::ycp;
use anyhow::Result;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use yi_proto::{error_codes, AppError};

const AUTH_SESSION_TTL_MS: i64 = 10 * 60_000;
const MAX_AUTH_SESSIONS: usize = 32;
const MAX_AUTH_LINE_BYTES: usize = 512 * 1024;
const MAX_QR_DATA_URL_LEN: usize = 360_000;
const START_INITIAL_WAIT_MS: u64 = 1_500;

#[derive(Debug, Clone)]
pub(super) struct AuthTarget {
    pub connector_id: Option<String>,
    pub manifest_id: Option<String>,
    pub manifest_dir: Option<String>,
}

impl AuthTarget {
    fn matches_existing(&self, connector_id: &str) -> bool {
        self.connector_id
            .as_deref()
            .is_some_and(|cid| cid == connector_id)
    }

    fn matches_new(&self, manifest_id: Option<&str>, manifest_dir: Option<&str>) -> bool {
        if self.connector_id.is_some() {
            return false;
        }
        let req_id = manifest_id.map(str::trim).filter(|s| !s.is_empty());
        let req_dir = manifest_dir.map(str::trim).filter(|s| !s.is_empty());
        if req_id.is_none() && req_dir.is_none() {
            return false;
        }
        if let Some(rid) = req_id {
            if self.manifest_id.as_deref() != Some(rid) {
                return false;
            }
        }
        if let Some(rdir) = req_dir {
            if !self
                .manifest_dir
                .as_deref()
                .is_some_and(|d| d.eq_ignore_ascii_case(rdir))
            {
                return false;
            }
        }
        true
    }
}

#[derive(Debug, Clone)]
pub(super) struct OwnerHint {
    pub id: String,
    pub label: Option<String>,
}

#[derive(Debug, Clone)]
pub(super) struct ConfirmedAuthPayload {
    pub config_patch: serde_json::Map<String, Value>,
    pub owner_hint: Option<OwnerHint>,
}

#[derive(Debug, Clone)]
struct AuthSessionState {
    id: String,
    target: AuthTarget,
    status: String,
    qr: Option<Value>,
    account_hint: Option<String>,
    message: Option<String>,
    input_prompt: Option<String>,
    input_fields: Option<Value>,
    account_label: Option<String>,
    detail: Option<String>,
    retryable: Option<bool>,
    config_patch: Option<serde_json::Map<String, Value>>,
    owner_hint: Option<OwnerHint>,
    secondary_auth: bool,
    secondary_applied: bool,
    claim_owner: bool,
    created_at: i64,
    expires_at: i64,
    updated_at: i64,
}

impl AuthSessionState {
    fn is_terminal(&self) -> bool {
        matches!(
            self.status.as_str(),
            "confirmed" | "expired" | "cancelled" | "error"
        )
    }

    fn to_public_json(&self) -> Value {
        let provided_keys: Vec<String> = self
            .config_patch
            .as_ref()
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default();
        let owner_hint = self.owner_hint.as_ref().map(|o| {
            json!({
                "id": o.id,
                "label": o.label,
            })
        });
        json!({
            "authSessionId": self.id,
            "status": self.status,
            "qr": self.qr,
            "accountHint": self.account_hint,
            "message": self.message,
            "inputPrompt": self.input_prompt,
            "inputFields": self.input_fields,
            "accountLabel": self.account_label,
            "detail": self.detail,
            "retryable": self.retryable,
            "providedKeys": provided_keys,
            "ownerHint": owner_hint,
            "secondaryAuth": self.secondary_auth,
            "expiresAt": self.expires_at,
            "updatedAt": self.updated_at,
        })
    }
}

struct AuthSessionEntry {
    state: Arc<Mutex<AuthSessionState>>,
    stdin_tx: Option<mpsc::Sender<String>>,
    stop_tx: Option<tokio::sync::watch::Sender<bool>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl AuthSessionEntry {
    fn terminate_child(&mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(true);
        }
        self.stdin_tx = None;
        if let Some(h) = self.task.take() {
            h.abort();
        }
    }
}

impl Drop for AuthSessionEntry {
    fn drop(&mut self) {
        self.terminate_child();
    }
}

#[derive(Default)]
pub(super) struct AuthSessionManager {
    sessions: Mutex<HashMap<String, AuthSessionEntry>>,
}

impl AuthSessionManager {
    /// Prune expired sessions and terminate any lingering auth subprocesses.
    pub(super) fn prune_expired(&self) {
        let now = now_ms();
        let mut guard = self.sessions.lock().unwrap();
        let expired_ids: Vec<String> = guard
            .iter()
            .filter_map(|(id, entry)| {
                let st = entry.state.lock().unwrap();
                if now >= st.expires_at {
                    Some(id.clone())
                } else {
                    None
                }
            })
            .collect();
        for id in expired_ids {
            if let Some(mut entry) = guard.remove(&id) {
                entry.terminate_child();
            }
        }
    }

    pub(super) fn cancel_all(&self) {
        let mut guard = self.sessions.lock().unwrap();
        for (_, mut entry) in guard.drain() {
            entry.terminate_child();
        }
    }

    pub(super) fn snapshot(&self, session_id: &str) -> Result<Value> {
        self.prune_expired();
        let guard = self.sessions.lock().unwrap();
        let entry = guard.get(session_id).ok_or_else(|| {
            AppError::coded(
                error_codes::NOT_FOUND,
                "connector.authSessionNotFound",
                format!("Auth session `{session_id}` not found or expired"),
            )
            .param("id", session_id)
        })?;
        let st = entry.state.lock().unwrap();
        Ok(st.to_public_json())
    }

    pub(super) fn cancel(&self, session_id: &str) -> Value {
        let mut guard = self.sessions.lock().unwrap();
        if let Some(mut entry) = guard.remove(session_id) {
            {
                let mut st = entry.state.lock().unwrap();
                st.status = "cancelled".into();
                st.updated_at = now_ms();
            }
            entry.terminate_child();
            json!({ "authSessionId": session_id, "status": "cancelled" })
        } else {
            json!({ "authSessionId": session_id, "status": "cancelled" })
        }
    }

    pub(super) async fn submit(&self, session_id: &str, input: Value) -> Result<Value> {
        self.prune_expired();
        let (tx, state_arc, prev_prompt, prev_fields) = {
            let guard = self.sessions.lock().unwrap();
            let entry = guard.get(session_id).ok_or_else(|| {
                AppError::coded(
                    error_codes::NOT_FOUND,
                    "connector.authSessionNotFound",
                    format!("Auth session `{session_id}` not found or expired"),
                )
                .param("id", session_id)
            })?;
            let mut st = entry.state.lock().unwrap();
            if st.status != "input_required" {
                return Err(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "connector.authSessionNotAwaitingInput",
                    format!(
                        "Auth session `{session_id}` is not awaiting input (status: {})",
                        st.status
                    ),
                )
                .param("id", session_id)
                .param("status", st.status.as_str())
                .into());
            }
            let tx = entry.stdin_tx.clone().ok_or_else(|| {
                AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "connector.authInputClosed",
                    "Auth subprocess input channel is closed",
                )
            })?;
            // Transition atomically under the lock BEFORE awaiting `tx.send` so concurrent submits
            // are serialized and fast subprocess terminal events (`confirmed`/`error`) can never be
            // overwritten back to `"working"`.
            let prev_prompt = st.input_prompt.take();
            let prev_fields = st.input_fields.take();
            st.status = "working".into();
            st.updated_at = now_ms();
            (tx, entry.state.clone(), prev_prompt, prev_fields)
        };

        let line = json!({ "action": "submit", "input": input }).to_string();
        if tx.send(line).await.is_err() {
            let mut st = state_arc.lock().unwrap();
            if st.status == "working" {
                st.status = "input_required".into();
                st.input_prompt = prev_prompt;
                st.input_fields = prev_fields;
                st.updated_at = now_ms();
            }
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "connector.authNotAcceptingInput",
                "Auth subprocess is no longer accepting input",
            )
            .into());
        }

        let snap = state_arc.lock().unwrap().to_public_json();
        Ok(snap)
    }

    /// Read-only lookup of confirmed auth credentials for `connectors.test` or pre-persistence validation.
    /// Does NOT consume or remove the session.
    pub(super) fn resolve_confirmed_readonly(
        &self,
        session_id: &str,
        connector_id: Option<&str>,
        manifest_id: Option<&str>,
        manifest_dir: Option<&str>,
    ) -> Result<ConfirmedAuthPayload> {
        self.prune_expired();
        let guard = self.sessions.lock().unwrap();
        let entry = guard.get(session_id).ok_or_else(|| {
            AppError::coded(
                error_codes::NOT_FOUND,
                "connector.authSessionNotFound",
                format!("Auth session `{session_id}` not found or expired"),
            )
            .param("id", session_id)
        })?;
        let st = entry.state.lock().unwrap();
        if st.secondary_auth {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "connector.authSecondaryAppliedImmediately",
                format!(
                    "Secondary auth session `{session_id}` is applied immediately and must not be passed to connectors.create/update"
                ),
            )
            .param("id", session_id)
            .into());
        }
        if st.status != "confirmed" {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "connector.authSessionNotConfirmed",
                format!(
                    "Auth session `{session_id}` is not confirmed yet (status: {})",
                    st.status
                ),
            )
            .param("id", session_id)
            .param("status", st.status.as_str())
            .into());
        }
        let scope_ok = match connector_id {
            Some(cid) => st.target.matches_existing(cid),
            None => st.target.matches_new(manifest_id, manifest_dir),
        };
        if !scope_ok {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "connector.authSessionMismatch",
                format!(
                    "Auth session `{session_id}` does not match the target connector"
                ),
            )
            .param("id", session_id)
            .into());
        }
        let patch = st.config_patch.clone().unwrap_or_default();
        Ok(ConfirmedAuthPayload {
            config_patch: patch,
            owner_hint: st.owner_hint.clone(),
        })
    }

    /// Consume and delete a confirmed auth session ONLY AFTER the caller persists credentials to DB.
    pub(super) fn consume(&self, session_id: &str) {
        let mut guard = self.sessions.lock().unwrap();
        if let Some(mut entry) = guard.remove(session_id) {
            entry.terminate_child();
        }
    }

    fn evict_if_full(map: &mut HashMap<String, AuthSessionEntry>) {
        if map.len() < MAX_AUTH_SESSIONS {
            return;
        }
        // Prefer evicting the oldest terminal session first; otherwise evict the oldest session overall.
        let oldest_terminal = map
            .iter()
            .filter_map(|(id, e)| {
                let st = e.state.lock().unwrap();
                st.is_terminal().then_some((st.created_at, id.clone()))
            })
            .min_by_key(|(ts, _)| *ts)
            .map(|(_, id)| id);
        let victim = oldest_terminal.or_else(|| {
            map.iter()
                .map(|(id, e)| (e.state.lock().unwrap().created_at, id.clone()))
                .min_by_key(|(ts, _)| *ts)
                .map(|(_, id)| id)
        });
        if let Some(vid) = victim {
            if let Some(mut entry) = map.remove(&vid) {
                entry.terminate_child();
            }
        }
    }
}

fn is_valid_qr_image_data_url(raw: &str) -> bool {
    if raw.len() > MAX_QR_DATA_URL_LEN {
        return false;
    }
    let lower = raw.to_ascii_lowercase();
    lower.starts_with("data:image/png;base64,")
        || lower.starts_with("data:image/jpeg;base64,")
        || lower.starts_with("data:image/webp;base64,")
}

fn is_valid_http_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 2048 || trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower.starts_with("https://") || lower.starts_with("http://")
}

fn apply_auth_event(state: &Arc<Mutex<AuthSessionState>>, msg: &Value) -> bool {
    let Some(ev) = msg.get("event").and_then(Value::as_str) else {
        return false;
    };
    let now = now_ms();
    let mut st = state.lock().unwrap();
    if st.status == "cancelled" {
        return true;
    }
    st.updated_at = now;
    match ev {
        "qr" => {
            let mut qr_obj = serde_json::Map::new();
            if let Some(content) = msg.get("qrContent").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
                qr_obj.insert("qrContent".into(), json!(content));
            }
            if let Some(img) = msg.get("qrImageDataUrl").and_then(Value::as_str).map(str::trim) {
                if is_valid_qr_image_data_url(img) {
                    qr_obj.insert("qrImageDataUrl".into(), json!(img));
                } else {
                    st.status = "error".into();
                    st.message = Some("Connector emitted an unsupported or oversized QR image data URL".into());
                    st.retryable = Some(false);
                    return true;
                }
            }
            if let Some(url) = msg.get("verificationUrl").and_then(Value::as_str).map(str::trim) {
                if is_valid_http_url(url) {
                    qr_obj.insert("verificationUrl".into(), json!(url));
                }
            }
            if let Some(code) = msg.get("userCode").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
                qr_obj.insert("userCode".into(), json!(code));
            }
            if let Some(hint) = msg.get("hint").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
                qr_obj.insert("hint".into(), json!(hint));
            }
            if let Some(sec) = msg.get("expiresInSec").and_then(Value::as_i64).filter(|s| *s > 0 && *s <= 3600) {
                qr_obj.insert("expiresAt".into(), json!(now + sec * 1000));
            }
            if !qr_obj.contains_key("qrContent")
                && !qr_obj.contains_key("qrImageDataUrl")
                && !qr_obj.contains_key("verificationUrl")
            {
                return false;
            }
            st.status = "pending".into();
            st.qr = Some(Value::Object(qr_obj));
            st.account_hint = None;
            st.input_prompt = None;
            st.input_fields = None;
            st.message = msg.get("message").and_then(Value::as_str).map(str::to_string);
            st.retryable = None;
            false
        }
        "status" => {
            let next = msg.get("status").and_then(Value::as_str).unwrap_or("pending");
            st.status = match next {
                "scanned" | "scaned" => "scanned".into(),
                "working" => "working".into(),
                _ => "pending".into(),
            };
            if let Some(ah) = msg.get("accountHint").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
                st.account_hint = Some(ah.to_string());
            }
            st.message = msg
                .get("message")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            false
        }
        "input_required" => {
            st.status = "input_required".into();
            st.input_prompt = msg.get("prompt").and_then(Value::as_str).map(str::to_string);
            st.input_fields = msg.get("fields").cloned();
            st.message = msg.get("message").and_then(Value::as_str).map(str::to_string);
            false
        }
        "confirmed" => {
            st.status = "confirmed".into();
            st.input_prompt = None;
            st.input_fields = None;
            st.retryable = None;
            st.account_label = msg.get("accountLabel").and_then(Value::as_str).map(str::to_string);
            st.detail = msg.get("detail").and_then(Value::as_str).map(str::to_string);
            st.message = msg.get("message").and_then(Value::as_str).map(str::to_string);
            st.config_patch = msg
                .get("configPatch")
                .and_then(Value::as_object)
                .cloned();
            st.owner_hint = msg.get("ownerHint").and_then(|oh| {
                let id = oh.get("id").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())?;
                let label = oh
                    .get("label")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                Some(OwnerHint {
                    id: id.to_string(),
                    label,
                })
            });
            true
        }
        "expired" => {
            st.status = "expired".into();
            st.message = msg
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| Some("QR code expired".into()));
            st.retryable = Some(true);
            true
        }
        "cancelled" => {
            st.status = "cancelled".into();
            st.message = msg
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| Some("Authorization cancelled".into()));
            st.retryable = Some(true);
            true
        }
        "error" => {
            st.status = "error".into();
            st.message = msg
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| Some("Authentication failed".into()));
            st.retryable = Some(msg.get("retryable").and_then(Value::as_bool).unwrap_or(true));
            true
        }
        _ => false,
    }
}

pub(super) fn merge_config_patch(base: Value, patch: &serde_json::Map<String, Value>) -> Value {
    let mut obj = match base {
        Value::Object(m) => m,
        _ => serde_json::Map::new(),
    };
    for (k, v) in patch {
        obj.insert(k.clone(), v.clone());
    }
    Value::Object(obj)
}

impl Engine {
    pub(super) async fn cmd_connectors_auth(&self, a: Value) -> Result<Value> {
        let action = a["action"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "common.missingParam",
                    "Missing required parameter `action`",
                )
                .param("param", "action")
            })?;

        match action {
            "start" => self.cmd_connectors_auth_start(a).await,
            "poll" => {
                let sid = a["authSessionId"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "common.missingParam",
                            "Missing required parameter `authSessionId`",
                        )
                        .param("param", "authSessionId")
                    })?;
                self.auth_sessions.snapshot(sid)
            }
            "submit" => {
                let sid = a["authSessionId"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "common.missingParam",
                            "Missing required parameter `authSessionId`",
                        )
                        .param("param", "authSessionId")
                    })?;
                let input = a.get("input").cloned().unwrap_or_else(|| json!({}));
                self.auth_sessions.submit(sid, input).await
            }
            "cancel" => {
                let sid = a["authSessionId"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "common.missingParam",
                            "Missing required parameter `authSessionId`",
                        )
                        .param("param", "authSessionId")
                    })?;
                Ok(self.auth_sessions.cancel(sid))
            }
            "revoke" => self.cmd_connectors_auth_revoke(a).await,
            other => Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "connector.authUnsupportedAction",
                format!("Unsupported connectors.auth action `{other}`"),
            )
            .param("action", other)
            .into()),
        }
    }

    pub(super) async fn invoke_connector_revoke_uat(
        &self,
        row: &crate::store::ExternalConnectorRow,
        user_open_id: Option<&str>,
        timeout_secs: u64,
    ) -> Result<bool> {
        let Some((first, rest)) = row.command.split_first() else {
            return Ok(false);
        };
        let (prog, extra) = ycp::resolve_managed_program(first);
        let mut cmd = tokio::process::Command::new(&prog);
        if let Some(arg) = extra {
            cmd.arg(arg);
        }
        cmd.args(rest)
            .arg("--revoke-uat")
            .env("PYTHONUTF8", "1")
            .env("PYTHONUNBUFFERED", "1")
            .env("YCP_CONNECTOR_ID", &row.id)
            .env("YCP_DATA_DIR", self.backend.data_dir())
            .env("YCP_CONFIG_JSON", row.config.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(uid) = user_open_id.filter(|s| !s.trim().is_empty()) {
            cmd.env("YCP_REVOKE_USER_OPEN_ID", uid.trim());
        }
        if !row.cwd.trim().is_empty() {
            cmd.current_dir(&row.cwd);
        }
        #[cfg(windows)]
        {
            cmd.creation_flags(0x0800_0000);
        }
        let child = crate::ycp::spawn_tokio(cmd)?;
        let output = tokio::time::timeout(
            std::time::Duration::from_secs(timeout_secs),
            child.wait_with_output(),
        )
        .await
        .map_err(|_| anyhow::anyhow!("Revoke UAT subprocess timed out"))??;
        Ok(output.status.success())
    }

    async fn cmd_connectors_auth_revoke(&self, a: Value) -> Result<Value> {
        let cid = a["id"]
            .as_str()
            .or_else(|| a["connectorId"].as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "common.missingParam",
                    "Missing required parameter `id`",
                )
                .param("param", "id")
            })?;
        let user_open_id = a["userOpenId"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let row = self.store.external_connector(cid).map_err(|_| {
            AppError::coded(
                error_codes::NOT_FOUND,
                "connector.notFound",
                format!("Connector `{cid}` not found"),
            )
            .param("id", cid)
        })?;

        let mut revoked_online = false;
        let mut online_err: Option<String> = None;
        if let Some(live) = self.ycp.live_of(cid) {
            let allow_stdio = self.connector_allow_stdio_mcp(cid);
            for srv in live.mcp_servers_snapshot() {
                if let Ok(tools) = crate::ycp::mcp_client::list_tools(&srv, allow_stdio).await {
                    if let Some(revoke_tool) = tools.iter().find(|t| t.name == "feishu_oauth_revoke") {
                        let args = match user_open_id {
                            Some(uid) => json!({ "user_open_id": uid }),
                            None => json!({}),
                        };
                        match crate::ycp::mcp_client::call_tool(&srv, allow_stdio, &revoke_tool.name, args).await {
                            Ok(val) if val.get("isError").and_then(Value::as_bool) != Some(true) => {
                                revoked_online = true;
                                break;
                            }
                            Ok(val) => {
                                let detail = val["content"]
                                    .as_array()
                                    .and_then(|arr| arr.first())
                                    .and_then(|item| item["text"].as_str())
                                    .unwrap_or("MCP tool returned isError=true");
                                online_err = Some(detail.to_string());
                            }
                            Err(e) => {
                                online_err = Some(format!("{e:#}"));
                            }
                        }
                    }
                }
            }
        }

        if !revoked_online {
            match self.invoke_connector_revoke_uat(&row, user_open_id, 10).await {
                Ok(true) => {
                    if let Some(live) = self.ycp.live_of(cid) {
                        let _ = live.notify(
                            "notifications/auth/updated",
                            json!({ "event": "uat_revoked", "userOpenId": user_open_id }),
                        );
                    }
                }
                Ok(false) => {
                    let suffix = online_err
                        .map(|e| format!(" ({e})"))
                        .unwrap_or_default();
                    anyhow::bail!(
                        "Failed to revoke user authorization for connector `{cid}`{suffix}"
                    );
                }
                Err(e) => {
                    let suffix = online_err
                        .map(|oe| format!("; online attempt: {oe}"))
                        .unwrap_or_default();
                    anyhow::bail!(
                        "Failed to revoke user authorization for connector `{cid}`: {e:#}{suffix}"
                    );
                }
            }
        }
        self.changed();
        Ok(json!({ "ok": true, "revoked": true }))
    }

    async fn cmd_connectors_auth_start(&self, a: Value) -> Result<Value> {
        self.auth_sessions.prune_expired();

        let secondary_auth = a["secondaryAuth"].as_bool().unwrap_or(false);
        let claim_owner = a["claimOwnerFromAuth"].as_bool().unwrap_or(true);
        let raw_config = a.get("config").cloned().unwrap_or_else(|| json!({}));
        let existing = if let Some(cid) = a["id"]
            .as_str()
            .or_else(|| a["connectorId"].as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let row = self.store.external_connector(cid).map_err(|_| {
                AppError::coded(
                    error_codes::NOT_FOUND,
                    "connector.notFound",
                    format!("Connector `{cid}` not found"),
                )
                .param("id", cid)
            })?;
            Some(row)
        } else {
            None
        };
        if secondary_auth && existing.is_none() {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "connector.authSecondaryRequiresSaved",
                "Secondary OAuth authorization requires an already saved connector `id`",
            )
            .into());
        }

        let config = match existing.as_ref() {
            Some(row) => merge_redacted_config(&row.config, &raw_config),
            None => raw_config,
        };

        let manifests = ycp::discover_local_manifests(&self.backend.data_dir(), None);
        // Security: identical trust boundary to `cmd_connectors_test`.
        let manifest = if let Some(row) = existing.as_ref() {
            if !row.manifest_dir.is_empty() {
                manifests
                    .iter()
                    .find(|m| m.dir.eq_ignore_ascii_case(&row.manifest_dir))
            } else {
                None
            }
        } else {
            let manifest_id = a["manifestId"].as_str().map(str::trim).filter(|s| !s.is_empty());
            let manifest_dir = a["manifestDir"].as_str().map(str::trim).filter(|s| !s.is_empty());
            manifests.iter().find(|m| {
                manifest_id.is_some_and(|id| m.id == id)
                    || manifest_dir.is_some_and(|d| m.dir.eq_ignore_ascii_case(d))
            })
        };

        let (cmd_vec, cwd, target): (Vec<String>, String, AuthTarget) = if let Some(row) = existing.as_ref() {
            let cmd = if !row.command.is_empty() {
                row.command.clone()
            } else {
                manifest.map(|m| m.command.clone()).unwrap_or_default()
            };
            let dir = if !row.cwd.is_empty() {
                row.cwd.clone()
            } else {
                manifest.map(|m| m.dir.clone()).unwrap_or_default()
            };
            (
                cmd,
                dir,
                AuthTarget {
                    connector_id: Some(row.id.clone()),
                    manifest_id: manifest.map(|m| m.id.clone()),
                    manifest_dir: if !row.manifest_dir.is_empty() {
                        Some(row.manifest_dir.clone())
                    } else {
                        manifest.map(|m| m.dir.clone())
                    },
                },
            )
        } else {
            let Some(m) = manifest else {
                return Err(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "connector.authUnverifiedConnector",
                    "Cannot start interactive auth for an unverified connector; select a discovered extension manifest or existing connector.",
                )
                .into());
            };
            (
                m.command.clone(),
                m.dir.clone(),
                AuthTarget {
                    connector_id: None,
                    manifest_id: Some(m.id.clone()),
                    manifest_dir: Some(m.dir.clone()),
                },
            )
        };

        let Some((first, rest)) = cmd_vec.split_first() else {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "connector.authNoManagedCommand",
                "Connector has no managed command configured",
            )
            .into());
        };

        let (prog, extra) = ycp::resolve_managed_program(first);
        let mut cmd = tokio::process::Command::new(&prog);
        if let Some(arg) = extra {
            cmd.arg(arg);
        }
        cmd.args(rest)
            .arg("--auth")
            .env("PYTHONUTF8", "1")
            .env("PYTHONUNBUFFERED", "1")
            .env("YCP_DATA_DIR", self.backend.data_dir())
            .env("YCP_CONFIG_JSON", config.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(ref row) = existing {
            cmd.env("YCP_CONNECTOR_ID", &row.id);
        }
        if secondary_auth {
            cmd.env("YCP_SECONDARY_AUTH", "1");
        }
        #[cfg(windows)]
        {
            cmd.creation_flags(0x0800_0000);
        }
        if !cwd.is_empty() {
            cmd.current_dir(&cwd);
        }

        let mut child = crate::ycp::spawn_tokio(cmd).map_err(|e| {
            AppError::coded(
                error_codes::INTERNAL,
                "connector.authLaunchFailed",
                format!("Failed to launch connector auth runtime `{prog}`: {e}"),
            )
            .param("program", prog.as_str())
            .param("cause", e.to_string())
        })?;
        let child_stdin = child.stdin.take();
        let child_stdout = child.stdout.take().ok_or_else(|| {
            AppError::coded(
                error_codes::INTERNAL,
                "connector.authStdoutUnavailable",
                "Auth subprocess stdout pipe unavailable",
            )
        })?;
        let child_stderr = child.stderr.take();

        let now = now_ms();
        let session_id = short_id("auth");
        let state = Arc::new(Mutex::new(AuthSessionState {
            id: session_id.clone(),
            target,
            status: "starting".into(),
            qr: None,
            account_hint: None,
            message: None,
            input_prompt: None,
            input_fields: None,
            account_label: None,
            detail: None,
            retryable: None,
            config_patch: None,
            owner_hint: None,
            secondary_auth,
            secondary_applied: false,
            claim_owner,
            created_at: now,
            expires_at: now + AUTH_SESSION_TTL_MS,
            updated_at: now,
        }));
        let notify = Arc::new(tokio::sync::Notify::new());
        let (stdin_tx, mut stdin_rx) = mpsc::channel::<String>(16);
        let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);

        let state_bg = state.clone();
        let notify_bg = notify.clone();
        let engine_bg = self.arc();
        let task = tokio::spawn(async move {
            // Drain stderr safely (bounded per-line and total 4 KiB bytes) so the pipe never blocks
            // and multi-byte UTF-8 or invalid byte sequences never panic or stall draining.
            let stderr_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
            let stderr_handle = child_stderr.map(|err_pipe| {
                let buf_ref = stderr_buf.clone();
                tokio::spawn(async move {
                    let mut r = BufReader::new(err_pipe);
                    while let Ok(Some(line)) = crate::ycp::read_lossy_bounded_line(&mut r, 4096).await {
                        let mut b = buf_ref.lock().unwrap();
                        if b.len() < 4096 {
                            if !b.is_empty() && b.len() < 4096 {
                                b.push(b'\n');
                            }
                            let remain = 4096 - b.len();
                            let bytes = line.as_bytes();
                            b.extend_from_slice(&bytes[..bytes.len().min(remain)]);
                        }
                    }
                })
            });

            // Forward stdin lines from `submit` actions.
            let stdin_handle = child_stdin.map(|mut w| {
                tokio::spawn(async move {
                    while let Some(msg) = stdin_rx.recv().await {
                        if w.write_all(msg.as_bytes()).await.is_err()
                            || w.write_all(b"\n").await.is_err()
                            || w.flush().await.is_err()
                        {
                            break;
                        }
                    }
                })
            });

            let mut reader = BufReader::new(child_stdout);
            let deadline = tokio::time::Instant::now()
                + std::time::Duration::from_millis(AUTH_SESSION_TTL_MS as u64);

            loop {
                tokio::select! {
                    _ = stop_rx.changed() => {
                        let _ = child.start_kill();
                        break;
                    }
                    _ = tokio::time::sleep_until(deadline) => {
                        let _ = child.start_kill();
                        {
                            let mut st = state_bg.lock().unwrap();
                            if !st.is_terminal() {
                                st.status = "expired".into();
                                st.message = Some("Authentication session timed out".into());
                                st.retryable = Some(true);
                                st.updated_at = now_ms();
                            }
                        }
                        notify_bg.notify_waiters();
                        break;
                    }
                    line_res = crate::ycp::read_bounded_line(&mut reader, MAX_AUTH_LINE_BYTES) => {
                        match line_res {
                            Ok(Some(raw_line)) => {
                                let trimmed = raw_line.trim();
                                if trimmed.is_empty() {
                                    continue;
                                }
                                if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
                                    let is_done = apply_auth_event(&state_bg, &parsed);
                                    // G1: For secondaryAuth confirmation on an existing connector, apply owner claim
                                    // and hot-notify the live connector immediately, clear config_patch, and KEEP
                                    // the read-only `status: "confirmed"` snapshot in `auth_sessions` until TTL/cancel
                                    // so frontend `poll` reads the green confirmed state without hitting 404.
                                    let secondary_side_effect = {
                                        let mut st = state_bg.lock().unwrap();
                                        if st.status == "confirmed" && st.secondary_auth && !st.secondary_applied {
                                            st.secondary_applied = true;
                                            st.config_patch = None;
                                            st.target.connector_id.clone().map(|cid| {
                                                (cid, st.owner_hint.clone(), st.claim_owner)
                                            })
                                        } else {
                                            None
                                        }
                                    };
                                    if let Some((cid, owner_hint, should_claim)) = secondary_side_effect {
                                        if should_claim {
                                            if let Some(ref owner) = owner_hint {
                                                let bound_bots: Vec<String> = engine_bg
                                                    .store
                                                    .bindings_for_connector(&cid)
                                                    .unwrap_or_default()
                                                    .into_iter()
                                                    .filter(|b| b.enabled)
                                                    .map(|b| b.bot_id)
                                                    .collect();
                                                engine_bg
                                                    .apply_auth_owner_claim(&cid, &owner.id, &bound_bots)
                                                    .await;
                                            }
                                        }
                                        if let Some(live) = engine_bg.ycp.live_of(&cid) {
                                            let _ = live.notify(
                                                "notifications/auth/updated",
                                                json!({
                                                    "event": "uat_updated",
                                                    "userOpenId": owner_hint.as_ref().map(|o| o.id.as_str()),
                                                }),
                                            );
                                        }
                                        engine_bg.changed();
                                    }
                                    notify_bg.notify_waiters();
                                    if is_done {
                                        let _ = tokio::time::timeout(
                                            std::time::Duration::from_secs(2),
                                            child.wait(),
                                        ).await;
                                        let _ = child.start_kill();
                                        break;
                                    }
                                }
                            }
                            Ok(None) => {
                                let status = child.wait().await.ok();
                                if let Some(h) = stderr_handle.as_ref() {
                                    let _ = tokio::time::timeout(std::time::Duration::from_millis(200), async {
                                        while !h.is_finished() {
                                            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                                        }
                                    }).await;
                                }
                                {
                                    let mut st = state_bg.lock().unwrap();
                                    if !st.is_terminal() {
                                        let err_bytes = stderr_buf.lock().unwrap().clone();
                                        let err_text = String::from_utf8_lossy(&err_bytes).trim().to_string();
                                        st.status = "error".into();
                                        st.retryable = Some(true);
                                        st.updated_at = now_ms();
                                        if !err_text.is_empty() {
                                            st.message = Some(err_text);
                                        } else if let Some(code) = status.and_then(|s| s.code()) {
                                            st.message = Some(format!("Auth process exited unexpectedly (code {code})"));
                                        } else {
                                            st.message = Some("Auth process exited before completing authentication".into());
                                        }
                                    }
                                }
                                notify_bg.notify_waiters();
                                break;
                            }
                            Err(_) => {
                                let _ = child.start_kill();
                                {
                                    let mut st = state_bg.lock().unwrap();
                                    if !st.is_terminal() {
                                        st.status = "error".into();
                                        st.message = Some("Connector emitted an oversized or invalid auth payload".into());
                                        st.retryable = Some(false);
                                        st.updated_at = now_ms();
                                    }
                                }
                                notify_bg.notify_waiters();
                                break;
                            }
                        }
                    }
                }
            }

            if let Some(h) = stdin_handle {
                h.abort();
            }
            if let Some(h) = stderr_handle {
                h.abort();
            }
        });

        {
            let mut map = self.auth_sessions.sessions.lock().unwrap();
            AuthSessionManager::evict_if_full(&mut map);
            map.insert(
                session_id.clone(),
                AuthSessionEntry {
                    state: state.clone(),
                    stdin_tx: Some(stdin_tx),
                    stop_tx: Some(stop_tx),
                    task: Some(task),
                },
            );
        }

        // Wait briefly for the first meaningful event (typically the initial QR payload) so the UI
        // can render immediately without waiting for an extra poll cycle. Register `notified` BEFORE
        // checking `state` so no wakeup can be lost between check and await.
        let wait_deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(START_INITIAL_WAIT_MS);
        loop {
            let notified = notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let st = state.lock().unwrap();
                if st.status != "starting" {
                    return Ok(st.to_public_json());
                }
            }
            let remaining = wait_deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            let _ = tokio::time::timeout(remaining, notified).await;
        }

        let snap = state.lock().unwrap().to_public_json();
        Ok(snap)
    }

    /// Add an owner sender identity to each given Bot's `owners` & `notify` list (trusted Owner action).
    pub(super) async fn apply_auth_owner_claim(&self, connector_id: &str, owner_id: &str, bot_ids: &[String]) {
        if owner_id.trim().is_empty() || bot_ids.is_empty() {
            return;
        }
        for bid in bot_ids {
            let _ = self
                .save_mut_with(bid, "user", false, |c| {
                    if let Some(entry) = c.owners.iter_mut().find(|o| o.connector_id == connector_id) {
                        if !entry.ids.iter().any(|x| x == owner_id) {
                            entry.ids.push(owner_id.to_string());
                        }
                    } else {
                        c.owners.push(crate::config::OwnerIdentity {
                            connector_id: connector_id.to_string(),
                            ids: vec![owner_id.to_string()],
                        });
                    }
                    if !c.notify.iter().any(|n| n == connector_id) {
                        c.notify.push(connector_id.to_string());
                    }
                    Ok(())
                })
                .await;
        }
    }
}
