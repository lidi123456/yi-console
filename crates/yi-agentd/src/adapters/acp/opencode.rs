//! OpenCode-specific ACP helpers (`opencode acp`) and local SQLite database path resolution.

use super::{prompt_usage, Pending, State};
use crate::hub::Emitter;
use serde_json::{json, Value};
use std::path::PathBuf;
use yi_proto::{ErrorDetail, EventBody, Usage};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct OpencodeEffortOption {
    pub(crate) config_id: String,
    pub(crate) current: Option<String>,
    pub(crate) levels: Vec<String>,
    pub(crate) default_value: Option<String>,
}

#[derive(Default)]
pub(super) struct OpencodeState {
    pub(super) enabled: bool,
    /// OpenCode v2 exposes model selection via `configOptions` (`id: "model"`) and rejects
    /// legacy `session/set_model` with `-32601`; switch models via `session/set_config_option`.
    pub(super) config_model: bool,
    /// Thinking effort chosen in Yi Console (`None` = use OpenCode's default variant).
    pub(super) effort: Option<String>,
    /// Reset OpenCode's `effort` option back to its `"default"` sentinel once the session settles
    /// (when the user explicitly cleared effort or resumed a session whose saved variant differs).
    pub(super) reset_effort: bool,
    /// ACP `configId` for OpenCode's effort option (usually `"effort"`).
    pub(super) effort_config_id: String,
    /// Non-default effort levels offered by OpenCode for the active model.
    pub(super) effort_levels: Vec<String>,
    /// Raw ACP `"default"` sentinel value offered by OpenCode for the active model, if any.
    pub(super) effort_default: Option<String>,
    /// Raw ACP `currentValue` of OpenCode's effort option (`Some("default")`, `Some("high")`, or `None`).
    pub(super) effort_current: Option<String>,
    /// In-flight `Pending::SetEffort`: `(target_hub_effort, prev_raw_current)` so errors roll back only
    /// when no newer user pick superseded it and restore OpenCode's last confirmed effort.
    pub(super) effort_inflight: Option<(Option<String>, Option<String>)>,
    /// Latest USD cost reported by `usage_update` (cumulative across the session in OpenCode v2).
    pub(super) seen_cost_usd: f64,
    /// Incremental USD cost accumulated during the active turn.
    pub(super) turn_cost_usd: f64,
}

impl OpencodeState {
    /// Clear per-model effort options when a `SetModel` response omits `configOptions` (e.g. OpenCode v1)
    /// so the previous model's capabilities never leak onto the newly selected model.
    pub(super) fn clear_effort_options(&mut self) {
        self.effort_levels.clear();
        self.effort_default = None;
        self.effort_current = None;
    }
}

/// Convert OpenCode's raw ACP `effort.currentValue` into Yi Console's Hub effort (`None` = Default).
pub(super) fn opencode_raw_to_hub_effort(raw: Option<&str>, default_val: Option<&str>) -> Option<String> {
    let val = raw.filter(|s| !s.is_empty())?;
    if val.eq_ignore_ascii_case("default") || default_val.is_some_and(|d| d == val) {
        None
    } else {
        Some(val.to_string())
    }
}

/// Extract the active model id from OpenCode's ACP `configOptions` (`id == "model"` or `category == "model"`).
pub(crate) fn opencode_config_model_id(v: &Value) -> Option<String> {
    v["configOptions"].as_array()?.iter().find_map(|o| {
        if o["id"].as_str() == Some("model") || o["category"].as_str() == Some("model") {
            o["currentValue"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        } else {
            None
        }
    })
}

/// Extract OpenCode's thinking effort option from ACP `configOptions` (`category == "thought_level"` or `id == "effort"`).
/// Strips OpenCode's `"default"` sentinel out of `levels` (recording it in `default_value`) because Yi Console's
/// picker already prepends its own Default choice (`""`).
pub(crate) fn opencode_effort_option(v: &Value) -> Option<OpencodeEffortOption> {
    let opt = v["configOptions"].as_array()?.iter().find(|o| {
        o["category"].as_str() == Some("thought_level") || o["id"].as_str() == Some("effort")
    })?;
    let config_id = opt["id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or("effort")
        .to_string();
    let current = opt["currentValue"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let mut levels = Vec::new();
    let mut default_value = None;
    for entry in opt["options"].as_array().into_iter().flatten() {
        let items: Vec<&Value> = if let Some(group) = entry["options"].as_array() {
            group.iter().collect()
        } else {
            vec![entry]
        };
        for item in items {
            let Some(val) = item["value"].as_str().filter(|s| !s.is_empty()) else {
                continue;
            };
            if val.eq_ignore_ascii_case("default") {
                if default_value.is_none() {
                    default_value = Some(val.to_string());
                }
            } else if !levels.iter().any(|existing| existing == val) {
                levels.push(val.to_string());
            }
        }
    }
    Some(OpencodeEffortOption {
        config_id,
        current,
        levels,
        default_value,
    })
}

/// Update OpenCode's tracked effort levels and current value from an ACP frame carrying `configOptions`.
/// Returns `true` when `configOptions` was present in `v` (so absence of an effort option means the
/// active model has no configurable effort levels).
pub(super) fn read_opencode_effort(st: &mut State, v: &Value) -> bool {
    if !v["configOptions"].is_array() {
        return false;
    }
    if let Some(opt) = opencode_effort_option(v) {
        st.opencode.effort_config_id = opt.config_id;
        st.opencode.effort_levels = opt.levels;
        st.opencode.effort_default = opt.default_value;
        st.opencode.effort_current = opt.current;
    } else {
        st.opencode.effort_levels.clear();
        st.opencode.effort_default = None;
        st.opencode.effort_current = None;
    }
    true
}

/// Send OpenCode's `session/set_config_option` for the desired thinking effort (or reset to `"default"`)
/// once no model/effort switch is in flight.
pub(super) fn next_opencode_effort(st: &mut State) -> Option<Value> {
    if !st.opencode.enabled
        || st.loading
        || st.session_id.is_none()
        || st.switching.is_some()
        || st
            .pending
            .values()
            .any(|p| matches!(p, Pending::SetModel | Pending::SetEffort))
    {
        return None;
    }
    let config_id = if st.opencode.effort_config_id.is_empty() {
        "effort"
    } else {
        st.opencode.effort_config_id.as_str()
    };
    if let Some(want) = st.opencode.effort.clone() {
        if st.opencode.effort_current.as_deref() == Some(want.as_str())
            || !st.opencode.effort_levels.iter().any(|l| l == &want)
        {
            return None;
        }
        let prev = st.opencode.effort_current.clone();
        st.opencode.effort_inflight = Some((Some(want.clone()), prev));
        st.opencode.effort_current = Some(want.clone());
        return Some(st.req(
            Pending::SetEffort,
            "session/set_config_option",
            json!({"sessionId": st.session_id, "configId": config_id, "value": want}),
        ));
    }
    if st.opencode.reset_effort {
        st.opencode.reset_effort = false;
        let def = st.opencode.effort_default.clone()?;
        if st.opencode.effort_current.as_deref() == Some(def.as_str()) {
            return None;
        }
        let prev = st.opencode.effort_current.clone();
        st.opencode.effort_inflight = Some((None, prev));
        st.opencode.effort_current = Some(def.clone());
        return Some(st.req(
            Pending::SetEffort,
            "session/set_config_option",
            json!({"sessionId": st.session_id, "configId": config_id, "value": def}),
        ));
    }
    None
}

/// Handle a rejected OpenCode `Pending::SetEffort`: restore the last confirmed raw value, and if no newer
/// user pick superseded this request, roll back both adapter state and Hub/SQLite `SessionInfo.effort`.
pub(super) fn handle_opencode_effort_error(st: &mut State, em: &Emitter, msg: String) {
    let Some((failed_target, prev_raw)) = st.opencode.effort_inflight.take() else {
        st.opencode.effort = None;
        st.opencode.reset_effort = false;
        st.opencode.effort_current = None;
        em.event(EventBody::error_coded(
            ErrorDetail::new("model.effortFailed").param("cause", msg.clone()),
            format!("Failed to set thinking level: {msg}"),
        ));
        return;
    };
    st.opencode.effort_current = prev_raw.clone();
    let still_matches = match (&failed_target, &st.opencode.effort, st.opencode.reset_effort) {
        (Some(t), Some(cur), false) => t == cur,
        (None, None, _) => true,
        _ => false,
    };
    // A newer effort pick already arrived while this request was in flight: leave it intact so
    // `next_opencode_effort` immediately sends it without clobbering Hub or flashing a stale error.
    if !still_matches {
        return;
    }
    let actual_hub = opencode_raw_to_hub_effort(prev_raw.as_deref(), st.opencode.effort_default.as_deref());
    st.opencode.effort = actual_hub.clone();
    st.opencode.reset_effort = false;
    em.effort_replaced(failed_target.as_deref(), actual_hub.as_deref());
    em.event(EventBody::error_coded(
        ErrorDetail::new("model.effortFailed").param("cause", msg.clone()),
        format!("Failed to set thinking level: {msg}"),
    ));
}

/// Extract `(plan_mode, base_mode)` from ACP `configOptions` (`id == "mode"` or `category == "mode"`).
pub(super) fn opencode_config_modes(r: &Value) -> (Option<String>, Option<String>) {
    let Some(opt) = r["configOptions"].as_array().and_then(|arr| {
        arr.iter()
            .find(|o| o["id"].as_str() == Some("mode") || o["category"].as_str() == Some("mode"))
    }) else {
        return (None, None);
    };
    let values: Vec<&str> = opt["options"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v["value"].as_str())
        .collect();
    let plan = values
        .iter()
        .copied()
        .find(|id| id.contains("plan"))
        .map(str::to_string);
    let current = opt["currentValue"].as_str();
    let base = current
        .filter(|id| !id.contains("plan"))
        .or_else(|| values.iter().copied().find(|id| !id.contains("plan")))
        .map(str::to_string);
    (plan, base)
}

/// Sync model, effort, or mode changes announced by OpenCode via `config_option_update`.
pub(super) fn apply_opencode_config_update(st: &mut State, em: &Emitter, u: &Value) {
    // Ignore early/replayed updates while `session/new`, `session/load`, or `session/resume` is still in flight;
    // the session response handler converges model, effort, and mode once the session is attached.
    if st.loading || st.session_id.is_none() {
        return;
    }
    let Some(arr) = u["configOptions"].as_array() else {
        return;
    };
    let switching = st.switching.is_some() || st.queued_model.is_some();
    let has_config = if !switching && st.opencode.effort_inflight.is_none() {
        read_opencode_effort(st, u)
    } else {
        false
    };
    let active_model = opencode_config_model_id(u).or_else(|| st.model_current.clone());
    if has_config && !switching {
        if let Some(model) = active_model.as_deref() {
            em.model_efforts(model, st.opencode.effort_levels.clone());
        }
        if st
            .opencode
            .effort
            .as_deref()
            .is_some_and(|e| !st.opencode.effort_levels.iter().any(|l| l == e))
        {
            st.opencode.effort = None;
        }
    }
    for opt in arr {
        let id = opt["id"].as_str().unwrap_or("");
        let cat = opt["category"].as_str().unwrap_or("");
        let Some(cur) = opt["currentValue"].as_str().filter(|s| !s.is_empty()) else {
            continue;
        };
        if id == "model" || cat == "model" {
            if !switching && st.model_current.as_deref() != Some(cur) {
                st.model_current = Some(cur.to_string());
                em.model(cur);
            }
        } else if id == "mode" || cat == "mode" {
            let plan = cur.contains("plan");
            if plan != (st.perm == "plan") {
                st.perm = if plan { "plan".into() } else { "default".into() };
                em.permission_mode(&st.perm);
            }
        }
    }
}

/// Track USD cost updates from OpenCode's ACP `usage_update` notifications.
/// During `session/load` / `session/resume` (`st.loading == true`), only advance the watermark
/// so replayed cumulative session cost is never double-counted into the next turn.
pub(super) fn opencode_usage_update(st: &mut State, u: &Value) {
    let currency = u["cost"]["currency"].as_str().unwrap_or("").trim();
    if !currency.eq_ignore_ascii_case("USD") {
        return;
    }
    let Some(amount) = u["cost"]["amount"].as_f64().filter(|c| *c > 0.0) else {
        return;
    };
    if st.loading {
        st.opencode.seen_cost_usd = st.opencode.seen_cost_usd.max(amount);
        return;
    }
    if amount > st.opencode.seen_cost_usd {
        st.opencode.turn_cost_usd += amount - st.opencode.seen_cost_usd;
        st.opencode.seen_cost_usd = amount;
    }
}

/// Read the cumulative USD cost already recorded for `session_id` in OpenCode's local SQLite DB.
pub(super) fn read_opencode_session_cost(db_path: &std::path::Path, session_id: &str) -> Option<f64> {
    use rusqlite::{Connection, OpenFlags};
    if session_id.is_empty() || !db_path.is_file() {
        return None;
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let con = Connection::open_with_flags(db_path, flags).ok()?;
    let _ = con.busy_timeout(std::time::Duration::from_millis(500));
    let has_table = |name: &str| -> bool {
        con.query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1 LIMIT 1",
            [name],
            |_| Ok(true),
        )
        .unwrap_or(false)
    };
    if has_table("session_v2") {
        if let Ok(cost) = con.query_row(
            "SELECT cost FROM session_v2 WHERE id = ?1 LIMIT 1",
            [session_id],
            |r| r.get::<_, f64>(0),
        ) {
            if cost > 0.0 {
                return Some(cost);
            }
        }
        if has_table("session_message") {
            let mut sum = 0.0f64;
            if let Ok(mut stmt) = con.prepare(
                "SELECT data FROM session_message WHERE session_id = ?1 AND type = 'assistant'",
            ) {
                if let Ok(rows) = stmt.query_map([session_id], |r| r.get::<_, String>(0)) {
                    for raw in rows.flatten() {
                        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                            if let Some(c) = v["cost"].as_f64().filter(|c| *c > 0.0) {
                                sum += c;
                            }
                        }
                    }
                }
            }
            if sum > 0.0 {
                return Some(sum);
            }
        }
    } else if has_table("message") {
        let mut sum = 0.0f64;
        if let Ok(mut stmt) = con.prepare("SELECT data FROM message WHERE session_id = ?1") {
            if let Ok(rows) = stmt.query_map([session_id], |r| r.get::<_, String>(0)) {
                for raw in rows.flatten() {
                    if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                        if let Some(c) = v["cost"].as_f64().filter(|c| *c > 0.0) {
                            sum += c;
                        }
                    }
                }
            }
        }
        if sum > 0.0 {
            return Some(sum);
        }
    }
    None
}

/// Initialize OpenCode's cumulative USD cost watermark from an explicit SQLite DB path after resuming a session.
pub(super) fn seed_opencode_usage_from_db(st: &mut State, db_path: &std::path::Path) {
    st.opencode.turn_cost_usd = 0.0;
    let Some(sid) = st.session_id.as_deref() else {
        return;
    };
    if let Some(cost) = read_opencode_session_cost(db_path, sid) {
        st.opencode.seen_cost_usd = st.opencode.seen_cost_usd.max(cost);
    }
}

/// Initialize OpenCode's cumulative USD cost watermark from the host's `opencode.db` on `session/load` or `session/resume`.
pub(super) fn seed_opencode_usage(st: &mut State) {
    st.opencode.turn_cost_usd = 0.0;
    let Some(db) = opencode_db_path() else {
        return;
    };
    seed_opencode_usage_from_db(st, &db);
}

/// Combine ACP `session/prompt` result `usage` with any incremental USD cost tracked during the turn.
pub(super) fn take_opencode_prompt_usage(st: &mut State, r: &Value) -> Option<Usage> {
    let cost = std::mem::take(&mut st.opencode.turn_cost_usd);
    let mut usage = prompt_usage(&r["usage"]).unwrap_or_default();
    if cost > 0.0 {
        usage.cost_usd = cost;
    }
    (usage.input_tokens
        + usage.output_tokens
        + usage.cache_read_tokens
        + usage.cache_write_tokens
        > 0
        || usage.cost_usd > 0.0)
        .then_some(usage)
}

/// OpenCode shell results place the process exit code in `rawOutput.metadata.exit`.
/// Append `exit code: N` on non-zero exits so the timeline highlights failed commands.
pub(super) fn opencode_exit_suffix(u: &Value) -> Option<String> {
    let code = u["rawOutput"]["metadata"]["exit"].as_i64()?;
    (code != 0).then(|| format!("exit code: {code}"))
}

/// Candidate paths for OpenCode's local SQLite database (`opencode.db`), in priority order.
pub fn opencode_db_candidates_with_home(
    host_home: &std::path::Path,
    opencode_db_env: Option<&str>,
    xdg_data_home: Option<&str>,
    local_app_data: Option<&str>,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(p) = opencode_db_env.map(str::trim).filter(|s| !s.is_empty()) {
        out.push(PathBuf::from(p));
    }
    if let Some(xdg) = xdg_data_home.map(str::trim).filter(|s| !s.is_empty()) {
        out.push(PathBuf::from(xdg).join("opencode").join("opencode.db"));
    }
    out.push(
        host_home
            .join(".local")
            .join("share")
            .join("opencode")
            .join("opencode.db"),
    );
    if cfg!(target_os = "macos") {
        out.push(
            host_home
                .join("Library")
                .join("Application Support")
                .join("opencode")
                .join("opencode.db"),
        );
    }
    if let Some(local) = local_app_data.map(str::trim).filter(|s| !s.is_empty()) {
        out.push(PathBuf::from(local).join("opencode").join("opencode.db"));
    }
    out
}

/// Locate the active OpenCode SQLite database file on disk, if present.
pub fn opencode_db_path() -> Option<PathBuf> {
    let home = crate::paths::home();
    let db_env = std::env::var("OPENCODE_DB").ok();
    let xdg = std::env::var("XDG_DATA_HOME").ok();
    let local = std::env::var("LOCALAPPDATA").ok();
    opencode_db_candidates_with_home(
        &home,
        db_env.as_deref(),
        xdg.as_deref(),
        local.as_deref(),
    )
    .into_iter()
    .find(|p| p.is_file())
}
