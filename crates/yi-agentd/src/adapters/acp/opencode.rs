//! OpenCode-specific ACP helpers (`opencode acp`) and local SQLite database path resolution.

use super::{prompt_usage, State};
use crate::hub::Emitter;
use serde_json::Value;
use std::path::PathBuf;
use yi_proto::Usage;

#[derive(Default)]
pub(super) struct OpencodeState {
    pub(super) enabled: bool,
    /// OpenCode v2 exposes model selection via `configOptions` (`id: "model"`) and rejects
    /// legacy `session/set_model` with `-32601`; switch models via `session/set_config_option`.
    pub(super) config_model: bool,
    /// Latest USD cost reported by `usage_update` (cumulative across the session in OpenCode v2).
    pub(super) seen_cost_usd: f64,
    /// Incremental USD cost accumulated during the active turn.
    pub(super) turn_cost_usd: f64,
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

/// Sync model or mode changes announced by OpenCode via `config_option_update`.
pub(super) fn apply_opencode_config_update(st: &mut State, em: &Emitter, u: &Value) {
    let Some(arr) = u["configOptions"].as_array() else {
        return;
    };
    for opt in arr {
        let id = opt["id"].as_str().unwrap_or("");
        let cat = opt["category"].as_str().unwrap_or("");
        let Some(cur) = opt["currentValue"].as_str().filter(|s| !s.is_empty()) else {
            continue;
        };
        if id == "model" || cat == "model" {
            if st.switching.is_none() && st.model_current.as_deref() != Some(cur) {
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
