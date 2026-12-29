use super::{BulkLane, ClientHub, HostConn};
use crate::hosts::HostKind;
use crate::rpc::RpcConn;
use anyhow::Result;
use serde_json::value::RawValue;
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use yi_proto::AppError;

/// Session-history read methods routed to the prewarmed `Session` bulk lane.
const SESSION_BULK_METHODS: &[&str] = &[
    "session.history",
    "session.userMessages",
    "session.taskEvents",
    "search.sessions",
    "search.messages",
];

/// File/git/CLI-history bulk methods routed to the lazy `Io` bulk lane.
const IO_BULK_METHODS: &[&str] = &[
    "history.read",
    "history.list",
    "fs.read",
    "fs.readNotebook",
    "fs.readNotebookOutput",
    "fs.grep",
    "nav.references",
    "git.changes",
    "git.show",
    "git.blob",
    "git.branchDiff",
    "git.refDiff",
    "git.reviewScope",
];

fn bulk_lane_for(method: &str) -> Option<BulkLane> {
    if SESSION_BULK_METHODS.contains(&method) {
        Some(BulkLane::Session)
    } else if IO_BULK_METHODS.contains(&method) {
        Some(BulkLane::Io)
    } else {
        None
    }
}

/// Pure read-only methods on v2 daemons whose replies can pass through `ClientHub` as a
/// pre-serialized `Box<RawValue>` without building an intermediate `serde_json::Value` tree.
fn is_v2_raw_passthrough_method(method: &str) -> bool {
    matches!(
        method,
        "session.history"
            | "session.userMessages"
            | "session.taskEvents"
            | "search.sessions"
            | "search.messages"
            | "history.list"
            | "history.read"
            | "fs.read"
            | "fs.readNotebook"
            | "fs.readNotebookOutput"
            | "fs.list"
            | "fs.grep"
            | "fs.search"
            | "git.changes"
            | "git.show"
            | "git.blob"
            | "git.branchDiff"
            | "git.refDiff"
            | "git.reviewScope"
            | "nav.references"
    )
}

#[derive(serde::Deserialize, serde::Serialize)]
pub(super) struct SubscribeRawEnvelope {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    info: Option<Box<RawValue>>,
    #[serde(default)]
    events: Vec<Box<RawValue>>,
    #[serde(rename = "hasMore", default, skip_serializing_if = "Option::is_none")]
    has_more: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reset: Option<bool>,
    #[serde(rename = "serverNow", default, skip_serializing_if = "Option::is_none")]
    server_now: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    live: Option<Box<RawValue>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    terminal: Option<Box<RawValue>>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct HistoryRawEnvelope {
    #[serde(default)]
    events: Vec<Box<RawValue>>,
    #[serde(default)]
    has_more: bool,
}

#[derive(serde::Deserialize)]
struct InfoLastSeqOnly {
    #[serde(rename = "lastSeq", default)]
    last_seq: Option<i64>,
}

#[derive(serde::Deserialize)]
struct EventSeqOnly {
    #[serde(default)]
    seq: i64,
}

#[derive(serde::Deserialize)]
struct EventSeqKindOnly {
    #[serde(default)]
    seq: i64,
    #[serde(default)]
    kind: String,
}

fn raw_event_seq(ev: &RawValue) -> i64 {
    serde_json::from_str::<EventSeqOnly>(ev.get()).map(|e| e.seq).unwrap_or(0)
}

/// Extract maximum `seq` from a `RawValue` event list without constructing `serde_json::Value`.
/// Events returned by `yi-agentd` are strictly ascending by `seq`, so checking ends is O(1);
/// falls back to a full scan only if ends are out of order (e.g. synthetic test input).
#[derive(serde::Deserialize)]
struct SubscribeMetaOnly {
    #[serde(default)]
    events: Vec<EventSeqOnly>,
    #[serde(default)]
    reset: Option<bool>,
}

fn floor_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// O(1) fast extraction of `(max_seq, reset)` from canonical `yi-agentd` `session.subscribe`
/// responses ending with optional `,"reset":<bool>` immediately before `,"maxSeq":<i64>}`
/// without scanning `events`, `live`, or `terminal` payloads.
pub(super) fn try_extract_subscribe_tail_meta(raw: &str) -> Option<(i64, bool)> {
    let body = raw.strip_suffix('}')?;
    let max_start = floor_char_boundary(body, body.len().saturating_sub(48));
    let max_tail = &body[max_start..];
    let rel = max_tail.rfind(",\"maxSeq\":")?;
    let max_seq: i64 = max_tail[rel + ",\"maxSeq\":".len()..].parse().ok()?;
    let before_max = &body[..max_start + rel];
    let reset = before_max.ends_with(",\"reset\":true");
    Some((max_seq, reset))
}

const SUBSCRIBE_OFFLOAD_BYTES: usize = 64 * 1024;

async fn extract_subscribe_meta_async(raw: String) -> Result<(String, i64, bool)> {
    if let Some((max_seq, reset)) = try_extract_subscribe_tail_meta(&raw) {
        return Ok((raw, max_seq, reset));
    }
    if raw.len() > SUBSCRIBE_OFFLOAD_BYTES {
        let res = tokio::task::spawn_blocking(move || {
            let meta = serde_json::from_str::<SubscribeMetaOnly>(&raw)
                .map(|m| {
                    let max_seq = m.events.iter().map(|e| e.seq).max().unwrap_or(0);
                    (max_seq, m.reset == Some(true))
                })
                .unwrap_or((0, false));
            (raw, meta.0, meta.1)
        })
        .await?;
        return Ok(res);
    }
    let meta = serde_json::from_str::<SubscribeMetaOnly>(&raw)
        .map(|m| {
            let max_seq = m.events.iter().map(|e| e.seq).max().unwrap_or(0);
            (max_seq, m.reset == Some(true))
        })
        .unwrap_or((0, false));
    Ok((raw, meta.0, meta.1))
}

async fn parse_json_offload<T: serde::de::DeserializeOwned + Send + 'static>(raw: String) -> Result<T> {
    if raw.len() > SUBSCRIBE_OFFLOAD_BYTES {
        Ok(tokio::task::spawn_blocking(move || serde_json::from_str::<T>(&raw)).await??)
    } else {
        Ok(serde_json::from_str::<T>(&raw)?)
    }
}

async fn serialize_subscribe_offload(sub: SubscribeRawEnvelope) -> Result<String> {
    let approx_bytes: usize = sub.events.iter().map(|e| e.get().len()).sum();
    if approx_bytes > SUBSCRIBE_OFFLOAD_BYTES {
        Ok(tokio::task::spawn_blocking(move || serde_json::to_string(&sub)).await??)
    } else {
        Ok(serde_json::to_string(&sub)?)
    }
}

/// Minimum expected event gap before offloading an incremental `session.subscribe(sinceSeq > 0)`
/// catch-up onto `BulkLane::Session` on remote v2 SSH hosts. Smaller gaps (including 0-event idle
/// switch-backs) stay on the main channel as a single lightweight RPC.
const BULK_CATCHUP_MIN_DELTA: i64 = 8;

/// O(1) zero-parse splitter for canonical `yi-agentd` `session.history` replies of either shape:
/// - `{"events":[...],"hasMore":<bool>,"maxSeq":<i64>}`
/// - `{"events":[...],"sinceSeq":<i64>,"hasMore":<bool>,"maxSeq":<i64>}`
/// Returns `(events_array_slice, echoed_since_seq, has_more, max_seq)`.
pub(super) fn split_history_fast_with_since(raw: &str) -> Option<(&str, Option<i64>, bool, i64)> {
    if !raw.starts_with("{\"events\":[") {
        return None;
    }
    let body = raw.strip_suffix('}')?;
    let search_from = floor_char_boundary(body, body.len().saturating_sub(96));
    let tail_window = &body[search_from..];
    let (arr_end, since_echo, has_more_rest) = if let Some(rel) = tail_window.rfind("],\"sinceSeq\":") {
        let arr_end = search_from + rel + 1;
        let after_since = &body[arr_end + ",\"sinceSeq\":".len()..];
        let hm_rel = after_since.find(",\"hasMore\":")?;
        let since_seq: i64 = after_since[..hm_rel].parse().ok()?;
        (arr_end, Some(since_seq), &after_since[hm_rel + ",\"hasMore\":".len()..])
    } else {
        let rel = tail_window.rfind("],\"hasMore\":")?;
        let arr_end = search_from + rel + 1;
        (arr_end, None, &body[arr_end + ",\"hasMore\":".len()..])
    };
    let (has_more, rest) = if let Some(r) = has_more_rest.strip_prefix("true") {
        (true, r)
    } else if let Some(r) = has_more_rest.strip_prefix("false") {
        (false, r)
    } else {
        return None;
    };
    let max_seq: i64 = rest.strip_prefix(",\"maxSeq\":")?.parse().ok()?;
    let events_slice = &raw["{\"events\":".len()..arr_end];
    Some((events_slice, since_echo, has_more, max_seq))
}

/// O(1) zero-parse splitter for canonical `yi-agentd` `session.history` replies of the shape
/// `{"events":[...],"hasMore":<bool>,"maxSeq":<i64>}`. Returns `(events_array_slice, has_more, max_seq)`.
pub(super) fn split_history_fast(raw: &str) -> Option<(&str, bool, i64)> {
    let (events_slice, _, has_more, max_seq) = split_history_fast_with_since(raw)?;
    Some((events_slice, has_more, max_seq))
}

/// O(1) extraction of the first event's `seq` from a canonical `[{"seq":<i64>,...}]` JSON slice.
fn first_event_seq_fast(events_slice: &str) -> Option<i64> {
    let rest = events_slice.strip_prefix("[{\"seq\":")?;
    let end = rest.bytes().position(|b| !b.is_ascii_digit() && b != b'-')?;
    rest[..end].parse().ok()
}

/// Splice a borrowed `[...]` events JSON array (plus optional trailing delta events) into a small
/// `SubscribeRawEnvelope` in one contiguous allocation without parsing `events_array_json`.
pub(super) fn build_merged_subscribe_json_with_append(
    sub: &SubscribeRawEnvelope,
    events_array_json: &str,
    append: &[Box<RawValue>],
    has_more: Option<bool>,
    max_seq: i64,
) -> String {
    use std::fmt::Write as _;
    let append_bytes: usize = append.iter().map(|e| e.get().len() + 1).sum();
    let extra = sub.info.as_deref().map_or(0, |v| v.get().len())
        + sub.live.as_deref().map_or(0, |v| v.get().len())
        + sub.terminal.as_deref().map_or(0, |v| v.get().len());
    let mut out = String::with_capacity(events_array_json.len() + append_bytes + extra + 128);
    out.push('{');
    let mut need_comma = false;
    if let Some(info) = sub.info.as_deref() {
        out.push_str("\"info\":");
        out.push_str(info.get());
        need_comma = true;
    }
    if need_comma {
        out.push(',');
    }
    out.push_str("\"events\":");
    if append.is_empty() {
        out.push_str(events_array_json);
    } else if let Some(inner) = events_array_json
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
    {
        out.push('[');
        let mut need_ev_comma = !inner.trim().is_empty();
        if need_ev_comma {
            out.push_str(inner);
        }
        for ev in append {
            if need_ev_comma {
                out.push(',');
            }
            out.push_str(ev.get());
            need_ev_comma = true;
        }
        out.push(']');
    } else {
        out.push_str(events_array_json);
    }
    if let Some(more) = has_more {
        let _ = write!(&mut out, ",\"hasMore\":{more}");
    }
    if let Some(now) = sub.server_now {
        let _ = write!(&mut out, ",\"serverNow\":{now}");
    }
    if let Some(live) = sub.live.as_deref() {
        out.push_str(",\"live\":");
        out.push_str(live.get());
    }
    if let Some(term) = sub.terminal.as_deref() {
        out.push_str(",\"terminal\":");
        out.push_str(term.get());
    }
    // Emit `reset` immediately before trailing `maxSeq` so `try_extract_subscribe_tail_meta`
    // can check an exact anchored suffix regardless of `live`/`terminal` size.
    if let Some(reset) = sub.reset {
        let _ = write!(&mut out, ",\"reset\":{reset}");
    }
    let _ = write!(&mut out, ",\"maxSeq\":{max_seq}}}");
    out
}

/// Splice a borrowed `[...]` events JSON array into a small `SubscribeRawEnvelope` into a single
/// contiguous `String` without parsing or re-validating `events_array_json`.
pub(super) fn build_merged_subscribe_json(
    sub: &SubscribeRawEnvelope,
    events_array_json: &str,
    has_more: bool,
    max_seq: i64,
) -> String {
    build_merged_subscribe_json_with_append(sub, events_array_json, &[], Some(has_more), max_seq)
}

/// Apply fresh metadata from a forward-delta `session.subscribe` reply onto `sub` and classify
/// whether any destructive event (`reset`, `cleared`, `rewound`) invalidated the base history window.
fn apply_delta_env_metadata(
    sub: &mut SubscribeRawEnvelope,
    sub_reset: &mut bool,
    refetch_anchor: &mut i64,
    hist_max: i64,
    delta_env: SubscribeRawEnvelope,
) -> (bool, Vec<Box<RawValue>>) {
    let delta_max = raw_events_max_seq(&delta_env.events);
    let delta_info_last = delta_env
        .info
        .as_deref()
        .and_then(|raw| serde_json::from_str::<InfoLastSeqOnly>(raw.get()).ok())
        .and_then(|i| i.last_seq)
        .unwrap_or(0);
    *refetch_anchor = (*refetch_anchor).max(delta_max).max(delta_info_last);
    // Always synchronize session metadata from the newer `delta_env` (even when `invalidated == true`
    // and we refetch `events`), overwriting both `live` and `terminal` whenever `info` is present so
    // Structured<->Terminal switches never leave stale mode-specific fields behind.
    if delta_env.info.is_some() {
        sub.info = delta_env.info;
        sub.live = delta_env.live;
        sub.terminal = delta_env.terminal;
    } else {
        if delta_env.live.is_some() {
            sub.live = delta_env.live;
        }
        if delta_env.terminal.is_some() {
            sub.terminal = delta_env.terminal;
        }
    }
    if delta_env.server_now.is_some() {
        sub.server_now = delta_env.server_now;
    }
    if delta_env.reset.is_some() {
        sub.reset = delta_env.reset;
        *sub_reset = delta_env.reset == Some(true);
    }
    let mut invalidated = delta_env.reset == Some(true);
    let mut append = Vec::new();
    for ev in delta_env.events {
        if let Ok(meta) = serde_json::from_str::<EventSeqKindOnly>(ev.get()) {
            if matches!(meta.kind.as_str(), "cleared" | "rewound") {
                invalidated = true;
                break;
            }
            if meta.seq > hist_max {
                append.push(ev);
            }
        }
    }
    (invalidated, append)
}

/// When concurrent `session.history` raced slightly ahead of `session.subscribe(tail: 0)` on an
/// active running session (`hist_max > anchor`), safely trim trailing live events `seq > anchor`
/// without discarding and re-downloading the entire multi-MB history window.
///
/// Refuses to trim (returning `None` so caller refetches) if:
/// - `anchor <= 0` or skew exceeds `max_skew`,
/// - any dropped event `seq > anchor` is destructive (`cleared` or `rewound`), or
/// - the remaining tail does not end at `anchor` (indicating a gap/rewind affecting `anchor`).
///
/// Dropped live events `seq > anchor` are already guaranteed to arrive via live `session.event`
/// pushes because `session.subscribe` registered the subscription before reading `anchor`.
fn try_trim_safe_reverse_skew(
    events: &mut Vec<Box<RawValue>>,
    anchor: i64,
    max_skew: i64,
) -> Option<i64> {
    if anchor <= 0 || events.is_empty() {
        return None;
    }
    let hist_max = raw_events_max_seq(events);
    if hist_max <= anchor || (hist_max - anchor) > max_skew {
        return None;
    }
    let mut keep_len = events.len();
    while keep_len > 0 {
        let meta = serde_json::from_str::<EventSeqKindOnly>(events[keep_len - 1].get()).ok()?;
        if meta.seq <= anchor {
            break;
        }
        if matches!(meta.kind.as_str(), "cleared" | "rewound") {
            return None;
        }
        keep_len -= 1;
    }
    if keep_len == 0 {
        return None;
    }
    let last_kept_seq = raw_event_seq(&events[keep_len - 1]);
    if last_kept_seq != anchor {
        return None;
    }
    events.truncate(keep_len);
    Some(last_kept_seq)
}

fn raw_events_max_seq(events: &[Box<RawValue>]) -> i64 {
    match events {
        [] => 0,
        [only] => raw_event_seq(only),
        [first, .., last] => {
            let f = raw_event_seq(first);
            let l = raw_event_seq(last);
            if l >= f {
                l
            } else {
                events.iter().map(|e| raw_event_seq(e)).max().unwrap_or(0)
            }
        }
    }
}

impl ClientHub {
    pub(super) fn is_local_host(&self, host_id: &str) -> bool {
        host_id == "local"
            || self
                .store
                .lock()
                .unwrap()
                .hosts
                .iter()
                .any(|h| h.id == host_id && h.kind == HostKind::Local)
    }

    pub(super) fn peer_proto(c: &HostConn) -> u32 {
        let v = c.protocol_version.load(Ordering::SeqCst);
        if v > 0 {
            v
        } else {
            c.status
                .lock()
                .unwrap()
                .get("hello")
                .and_then(|h| h.get("protocol"))
                .and_then(Value::as_u64)
                .unwrap_or(yi_proto::PROTOCOL_VERSION as u64) as u32
        }
    }

    pub(super) async fn rpc_raw(&self, id: &str, method: &str, params: Value) -> Result<String> {
        let c = self.conn(id);
        let peer_proto = Self::peer_proto(&c);
        if peer_proto >= 2 && method == "session.subscribe" {
            let sid = params["sessionId"].as_str().map(str::to_string);
            let since_seq = params["sinceSeq"].as_i64().unwrap_or(0);
            let _sub_guard = match sid.as_deref() {
                Some(s) => Some(c.sub_lock(s).lock_owned().await),
                None => None,
            };
            let rpc = c
                .rpc()
                .filter(|r| !r.is_closed())
                .ok_or_else(|| AppError::disconnected("host.notConnected", "Host is not connected"))?;
            let (raw, mut cur, reset) = self.subscribe_raw(&c, &rpc, params, peer_proto).await?;
            if let Some(sid) = sid {
                let mut subs = c.subs.lock().unwrap();
                let e = subs.entry(sid).or_insert(0);
                if reset && cur > 0 {
                    *e = cur;
                } else {
                    cur = cur.max(since_seq).max(*e);
                    *e = cur;
                }
            }
            return Ok(raw);
        }
        if peer_proto >= 2 && is_v2_raw_passthrough_method(method) {
            let rpc = c
                .rpc()
                .filter(|r| !r.is_closed())
                .ok_or_else(|| AppError::disconnected("host.notConnected", "Host is not connected"))?;
            return match bulk_lane_for(method) {
                Some(lane) => match self.bulk_rpc(&c, lane).await {
                    Some(b) => match b.call_raw(method, params.clone()).await {
                        Err(_) if b.is_closed() => rpc.call_raw(method, params).await,
                        r => r,
                    },
                    None => rpc.call_raw(method, params).await,
                },
                None => rpc.call_raw(method, params).await,
            };
        }
        let v = self.rpc(id, method, params).await?;
        Ok(serde_json::to_string(&v)?)
    }

    pub(super) async fn rpc(&self, id: &str, method: &str, params: Value) -> Result<Value> {
        let c = self.conn(id);
        let sid = params["sessionId"].as_str().map(str::to_string);
        let since_seq = params["sinceSeq"].as_i64().unwrap_or(0);
        let _sub_guard = if matches!(method, "session.subscribe" | "session.unsubscribe") {
            match sid.as_deref() {
                Some(s) => Some(c.sub_lock(s).lock_owned().await),
                None => None,
            }
        } else {
            None
        };
        let rpc = c
            .rpc()
            .filter(|r| !r.is_closed())
            .ok_or_else(|| AppError::disconnected("host.notConnected", "Host is not connected"))?;
        let peer_proto = Self::peer_proto(&c);
        // Compound v1 downgrade for `agents.detect`: query legacy `tools.detect` + `acp.agents`
        // and synthesize the unified v2 `Vec<AgentInfo>` array.
        if method == yi_proto::methods::AGENTS_DETECT && peer_proto < 2 {
            let tools = rpc.call(yi_proto::methods::TOOLS_DETECT, params).await?;
            let acp_agents = rpc.call(yi_proto::methods::ACP_AGENTS, json!({})).await.ok();
            let agents = crate::compat::synthesize_agents(Some(&tools), acp_agents.as_ref());
            let mut st = c.status.lock().unwrap();
            if st["hello"].is_object() {
                st["hello"]["tools"] = tools;
                if let Some(acp) = acp_agents {
                    st["hello"]["acpAgents"] = acp;
                }
                st["hello"]["agents"] = agents.clone();
                c.bump_agents_ver();
            }
            return Ok(agents);
        }
        // Pre-session slash command queries do not exist on v1 daemons; degrade gracefully to an empty list.
        if method == yi_proto::methods::AGENTS_COMMANDS && peer_proto < 2 {
            return Ok(json!([]));
        }
        let agents_ver_before = c.agents_ver.load(Ordering::SeqCst);
        let (wire_method, wire_params) = if peer_proto < 2 {
            crate::compat::validate_v1_downgrade(method, &params)?;
            (
                crate::compat::downgrade_method(method),
                crate::compat::downgrade_params(method, params),
            )
        } else {
            (method, params)
        };
        let raw = match wire_method {
            "session.subscribe" => self.subscribe(&c, &rpc, wire_params, peer_proto).await?,
            m if bulk_lane_for(m).is_some() => {
                let lane = bulk_lane_for(m).unwrap();
                match self.bulk_rpc(&c, lane).await {
                    Some(b) => match b.call(wire_method, wire_params.clone()).await {
                        // The bulk channel dropped on its own: the main channel still works
                        Err(_) if b.is_closed() => rpc.call(wire_method, wire_params).await?,
                        r => r?,
                    },
                    None => rpc.call(wire_method, wire_params).await?,
                }
            }
            _ => rpc.call(wire_method, wire_params).await?,
        };
        let cached_acp = if matches!(
            method,
            yi_proto::methods::AGENTS_LATEST | yi_proto::methods::TOOLS_LATEST
        ) {
            c.status.lock().unwrap()["hello"].get("acpAgents").cloned()
        } else {
            None
        };
        let mut r =
            crate::compat::normalize_response_for_proto(method, raw, peer_proto, cached_acp.as_ref());
        match (method, sid) {
            ("session.subscribe", Some(sid)) => {
                let mut cur = r["events"]
                    .as_array()
                    .and_then(|a| a.iter().filter_map(|e| e["seq"].as_i64()).max())
                    .unwrap_or(0);
                let mut subs = c.subs.lock().unwrap();
                let e = subs.entry(sid).or_insert(0);
                if r["reset"].as_bool() == Some(true) && cur > 0 {
                    *e = cur;
                } else {
                    cur = cur.max(since_seq).max(*e);
                    *e = cur;
                }
            }
            ("session.unsubscribe", Some(sid)) => {
                c.subs.lock().unwrap().remove(&sid);
            }
            // Keep the cached host status in step, so a later host.status replay doesn't bring back the old agent list.
            // No event here: a connected host.status makes the frontend refetch sessions; the caller updates its own state
            ("agents.detect", _) => {
                let mut st = c.status.lock().unwrap();
                if st["hello"].is_object() {
                    st["hello"]["agents"] = r.clone();
                    crate::compat::sync_legacy_hello_fields_from_agents(&mut st["hello"]);
                    c.bump_agents_ver();
                }
            }
            ("agents.latest" | "tools.latest", _) => {
                c.apply_latest_agents_snapshot(agents_ver_before, &mut r);
            }
            ("tools.detect", _) => {
                let mut st = c.status.lock().unwrap();
                if st["hello"].is_object() {
                    st["hello"]["tools"] = r.clone();
                    if peer_proto < 2 {
                        let acp = st["hello"].get("acpAgents").cloned();
                        st["hello"]["agents"] =
                            crate::compat::synthesize_agents(Some(&r), acp.as_ref());
                    }
                    c.bump_agents_ver();
                }
            }
            ("acp.agents", _) => {
                let mut st = c.status.lock().unwrap();
                if st["hello"].is_object() {
                    st["hello"]["acpAgents"] = r.clone();
                    if peer_proto < 2 {
                        let tools = st["hello"].get("tools").cloned();
                        st["hello"]["agents"] =
                            crate::compat::synthesize_agents(tools.as_ref(), Some(&r));
                    }
                    c.bump_agents_ver();
                }
            }
            _ => {}
        }
        Ok(r)
    }

    /// Obtain or lazily open the requested bulk RPC lane (direct local IPC on Local hosts,
    /// dedicated SSH exec stream on SSH hosts). Concurrent callers on the same lane coalesce via the
    /// per-lane open lock without holding `c.bulk` across network I/O; SSH channel-open failures are
    /// negatively cached for `conn_id` so constrained `MaxSessions` servers fall back immediately.
    pub(super) async fn bulk_rpc(&self, c: &HostConn, lane: BulkLane) -> Option<Arc<RpcConn>> {
        {
            let b = c.bulk.lock().await;
            if let Some(r) = b.slot(lane).as_ref().filter(|r| !r.is_closed()) {
                return Some(r.clone());
            }
            if b.is_disabled(lane) || (!b.local && b.cmd.is_none()) {
                return None;
            }
        }
        let _open_guard = match lane {
            BulkLane::Session => c.bulk_session_open.lock().await,
            BulkLane::Io => c.bulk_io_open.lock().await,
        };
        let (conn_id, is_local, cmd) = {
            let mut b = c.bulk.lock().await;
            if let Some(r) = b.slot(lane).as_ref().filter(|r| !r.is_closed()) {
                return Some(r.clone());
            }
            if let Some(stale) = b.slot_mut(lane).take() {
                stale.close();
            }
            if b.is_disabled(lane) {
                return None;
            }
            if !b.local && b.cmd.is_none() {
                return None;
            }
            (b.conn_id, b.local, b.cmd.clone())
        };

        if is_local {
            let Ok(Ok(stream)) =
                tokio::time::timeout(Duration::from_secs(5), crate::localipc::connect()).await
            else {
                return None;
            };
            let (r, w) = tokio::io::split(stream);
            let rpc = RpcConn::start(r, w, Arc::new(|_| {}));
            let mut b = c.bulk.lock().await;
            if b.conn_id != conn_id || !b.local {
                rpc.close();
                return None;
            }
            *b.slot_mut(lane) = Some(rpc.clone());
            return Some(rpc);
        }

        let cmd = cmd?;
        let s = c.ssh_session().filter(|s| !s.is_closed())?;
        let opened = s.exec_stream_timeout(&cmd, Duration::from_secs(15)).await;
        match opened {
            Ok(stream) => {
                let (r, w) = tokio::io::split(stream);
                // Notifications are already delivered on the main channel, and nothing subscribes here
                let rpc = RpcConn::start(r, w, Arc::new(|_| {}));
                let mut b = c.bulk.lock().await;
                if b.conn_id != conn_id {
                    rpc.close();
                    return None;
                }
                *b.slot_mut(lane) = Some(rpc.clone());
                Some(rpc)
            }
            Err(_) => {
                // If the underlying SSH session is still open, opening an extra channel failed
                // (commonly sshd `MaxSessions`); cache the failure for this `conn_id` to avoid
                // repeating 15s timeouts on every subsequent read.
                if !s.is_closed() {
                    let mut b = c.bulk.lock().await;
                    if b.conn_id == conn_id {
                        b.set_disabled(lane, true);
                    }
                }
                None
            }
        }
    }

    /// Best-effort bulk incremental catch-up (`sinceSeq > 0` with large expected gap) on remote v2 SSH hosts:
    /// runs lightweight `session.subscribe(sinceSeq: 0, tail: 0)` on the main channel in parallel with
    /// `session.history(sinceSeq: since, limit: bulk_limit)` on `BulkLane::Session` (1 RTT, zero main-channel
    /// head-of-line blocking). Returns `Ok(None)` to fall back safely to main-channel `session.subscribe`
    /// whenever the bulk lane drops, a burst exceeds `bulk_limit`, or destructive rewind/clear skew occurs.
    async fn subscribe_catchup_bulk(
        &self,
        rpc: &RpcConn,
        bulk: &RpcConn,
        sid_val: &Value,
        since: i64,
        expected_last_seq: i64,
        tail: u64,
    ) -> Result<Option<(String, i64, bool)>> {
        let delta = (expected_last_seq - since).max(1) as u64;
        let bulk_limit = (delta.saturating_add(32)).clamp(64, tail.max(200).saturating_add(64).min(2000));
        let sub_params = json!({ "sessionId": sid_val, "sinceSeq": 0, "tail": 0 });
        let hist_params = json!({ "sessionId": sid_val, "sinceSeq": since, "limit": bulk_limit });
        let (sub_res, hist_res) = tokio::join!(
            rpc.call_raw("session.subscribe", sub_params),
            bulk.call_raw("session.history", hist_params),
        );
        let sub_raw = sub_res?;
        let mut sub: SubscribeRawEnvelope = serde_json::from_str(&sub_raw)?;
        // Incremental catch-up responses omit `hasMore` (matching daemon `subscribe_backlog_line`).
        sub.has_more = None;
        let sub_ev_max = raw_events_max_seq(&sub.events);
        let info_last_seq = sub
            .info
            .as_deref()
            .and_then(|raw| serde_json::from_str::<InfoLastSeqOnly>(raw.get()).ok())
            .and_then(|i| i.last_seq);
        let Some(anchor) = (match info_last_seq {
            Some(ls) => Some(ls.max(sub_ev_max)),
            None if sub_ev_max > 0 => Some(sub_ev_max),
            None => None,
        }) else {
            return Ok(None);
        };
        let mut sub_reset = sub.reset == Some(true);

        if anchor == since {
            let out = build_merged_subscribe_json_with_append(&sub, "[]", &[], None, since);
            return Ok(Some((out, since, sub_reset)));
        }
        if anchor < since {
            return Ok(None);
        }

        let Ok(hist_raw) = hist_res else {
            return Ok(None);
        };

        if let Some((events_slice, since_echo, has_more, hist_max)) = split_history_fast_with_since(&hist_raw) {
            if since_echo == Some(since) {
                if !has_more && hist_max == anchor {
                    let out = build_merged_subscribe_json_with_append(&sub, events_slice, &[], None, hist_max);
                    return Ok(Some((out, hist_max, sub_reset)));
                }
                if !has_more && hist_max > since && hist_max < anchor && (anchor - hist_max) <= 64 {
                    let delta_params = json!({ "sessionId": sid_val, "sinceSeq": hist_max });
                    if let Ok(delta_raw) = rpc.call_raw("session.subscribe", delta_params).await {
                        if let Ok(delta_env) = parse_json_offload::<SubscribeRawEnvelope>(delta_raw).await {
                            let mut refetch_anchor = anchor;
                            let (invalidated, append) = apply_delta_env_metadata(
                                &mut sub,
                                &mut sub_reset,
                                &mut refetch_anchor,
                                hist_max,
                                delta_env,
                            );
                            if !invalidated {
                                sub.has_more = None;
                                let final_max = append
                                    .last()
                                    .map(|e| raw_event_seq(e))
                                    .unwrap_or(hist_max)
                                    .max(hist_max);
                                let out = build_merged_subscribe_json_with_append(
                                    &sub,
                                    events_slice,
                                    &append,
                                    None,
                                    final_max,
                                );
                                return Ok(Some((out, final_max, sub_reset)));
                            }
                        }
                    }
                    return Ok(None);
                }
                if hist_max > anchor && (hist_max - anchor) <= 64 {
                    if let Ok(mut hist) = parse_json_offload::<HistoryRawEnvelope>(hist_raw).await {
                        if let Some(final_max) = try_trim_safe_reverse_skew(&mut hist.events, anchor, 64) {
                            sub.events = hist.events;
                            sub.has_more = None;
                            return Ok(Some((serialize_subscribe_offload(sub).await?, final_max, sub_reset)));
                        }
                    }
                }
                return Ok(None);
            }

            // Older v2 daemon ignored `sinceSeq` and returned a tail slice: reject immediately when empty
            // or when fast O(1) prefix extraction proves `first_seq > since + 1`; non-canonical key order
            // falls through to `parse_json_offload` for authoritative verification.
            if events_slice == "[]"
                || first_event_seq_fast(events_slice).is_some_and(|first| first > since + 1)
                || hist_max < since
            {
                return Ok(None);
            }
            if hist_max > anchor && (hist_max - anchor) > 64 {
                return Ok(None);
            }
            if hist_max < anchor && (anchor - hist_max) > 64 {
                return Ok(None);
            }
        }

        // General/old-daemon JSON fallback: strip any overlapping `seq <= since` rows after verifying prefix coverage.
        let Ok(mut hist) = parse_json_offload::<HistoryRawEnvelope>(hist_raw).await else {
            return Ok(None);
        };
        let first_seq = hist.events.first().map(|e| raw_event_seq(e)).unwrap_or(0);
        if first_seq == 0 || first_seq > since + 1 {
            return Ok(None);
        }
        hist.events.retain(|e| raw_event_seq(e) > since);
        let hist_max = raw_events_max_seq(&hist.events);
        if hist_max == anchor {
            sub.events = hist.events;
            sub.has_more = None;
            return Ok(Some((serialize_subscribe_offload(sub).await?, hist_max, sub_reset)));
        }
        if hist_max > since && hist_max < anchor && (anchor - hist_max) <= 64 {
            let delta_params = json!({ "sessionId": sid_val, "sinceSeq": hist_max });
            if let Ok(delta_raw) = rpc.call_raw("session.subscribe", delta_params).await {
                if let Ok(delta_env) = parse_json_offload::<SubscribeRawEnvelope>(delta_raw).await {
                    let mut refetch_anchor = anchor;
                    let (invalidated, append) = apply_delta_env_metadata(
                        &mut sub,
                        &mut sub_reset,
                        &mut refetch_anchor,
                        hist_max,
                        delta_env,
                    );
                    if !invalidated {
                        hist.events.extend(append);
                        let final_max = raw_events_max_seq(&hist.events);
                        sub.events = hist.events;
                        sub.has_more = None;
                        return Ok(Some((serialize_subscribe_offload(sub).await?, final_max, sub_reset)));
                    }
                }
            }
            return Ok(None);
        }
        if hist_max > anchor && (hist_max - anchor) <= 64 {
            if let Some(final_max) = try_trim_safe_reverse_skew(&mut hist.events, anchor, 64) {
                sub.events = hist.events;
                sub.has_more = None;
                return Ok(Some((serialize_subscribe_offload(sub).await?, final_max, sub_reset)));
            }
        }
        Ok(None)
    }

    /// `session.subscribe` returning `(raw_json, max_seq, reset)`.
    /// - Small incremental catch-ups (`sinceSeq > 0`, delta <= 8) or Local hosts: single RPC on the
    ///   main channel with O(1) watermark extraction (zero parsing of `events`).
    /// - Large incremental catch-ups (`sinceSeq > 0`, expected delta > 8) on remote v2 hosts:
    ///   concurrent `session.subscribe(tail: 0)` on main + `session.history(sinceSeq)` on `session_bulk`
    ///   (1 RTT, zero main-channel head-of-line blocking), with automatic fallback to main on skew/errors.
    /// - Initial loads (`sinceSeq == 0`) on remote v2 hosts with `session_bulk`: concurrent
    ///   `session.subscribe(tail: 0)` on main + `session.history(limit: tail)` on `session_bulk` (1 RTT),
    ///   zero-parse splicing exact matches and small forward deltas, safely trimming harmless live-append
    ///   reverse skew without re-downloading, and refetching on destructive `/clear`/`rewind` skew.
    /// - Legacy v1 hosts: serial `session.subscribe(tail: 1)` then `session.history`.
    async fn subscribe_raw(
        &self,
        c: &HostConn,
        rpc: &RpcConn,
        mut params: Value,
        peer_proto: u32,
    ) -> Result<(String, i64, bool)> {
        // Strip client-internal hint before sending any wire RPC.
        let expected_last_seq = params
            .as_object_mut()
            .and_then(|m| m.remove("expectedLastSeq"))
            .and_then(|v| v.as_i64());
        let since = params["sinceSeq"].as_i64().unwrap_or(0);
        if since > 0 {
            let should_try_bulk = peer_proto >= 2
                && expected_last_seq.is_some_and(|exp| exp > since && (exp - since) > BULK_CATCHUP_MIN_DELTA)
                && !c.bulk.lock().await.local;
            if should_try_bulk {
                if let Some(bulk) = self.bulk_rpc(c, BulkLane::Session).await {
                    let sid_val = params["sessionId"].clone();
                    let tail = params["tail"].as_u64().unwrap_or(200);
                    if let Some(res) = self
                        .subscribe_catchup_bulk(rpc, &bulk, &sid_val, since, expected_last_seq.unwrap(), tail)
                        .await?
                    {
                        return Ok(res);
                    }
                }
            }
            let raw = rpc.call_raw("session.subscribe", params).await?;
            return extract_subscribe_meta_async(raw).await;
        }
        // Local IPC has sub-millisecond latency and no SSH flow-control window contention.
        if c.bulk.lock().await.local {
            let raw = rpc.call_raw("session.subscribe", params).await?;
            return extract_subscribe_meta_async(raw).await;
        }
        let Some(bulk) = self.bulk_rpc(c, BulkLane::Session).await else {
            let raw = rpc.call_raw("session.subscribe", params).await?;
            return extract_subscribe_meta_async(raw).await;
        };
        let tail = params["tail"].as_u64().unwrap_or(200);
        if tail == 0 {
            let raw = rpc.call_raw("session.subscribe", params).await?;
            return extract_subscribe_meta_async(raw).await;
        }
        if peer_proto < 2 {
            params["tail"] = json!(1);
            let mut r = rpc.call("session.subscribe", params.clone()).await?;
            // A window (rather than the events after sinceSeq) comes back for sinceSeq 0, or when the daemon reports a reset; older daemons have no `reset`
            let window = since == 0 || r["reset"].as_bool() == Some(true);
            let last = r["events"].as_array().and_then(|a| a.last()).and_then(|e| e["seq"].as_i64());
            if let (true, true, Some(last)) = (window, r["hasMore"].as_bool() == Some(true), last) {
                let hp = json!({"sessionId": params["sessionId"], "beforeSeq": last + 1, "limit": tail});
                let mut h = match bulk.call("session.history", hp.clone()).await {
                    Err(_) if bulk.is_closed() => rpc.call("session.history", hp).await?,
                    h => h?,
                };
                r["events"] = h["events"].take();
                r["hasMore"] = h["hasMore"].take();
            }
            let max_seq = r["events"]
                .as_array()
                .and_then(|a| a.iter().filter_map(|e| e["seq"].as_i64()).max())
                .unwrap_or(0);
            let reset = r["reset"].as_bool() == Some(true);
            return Ok((serde_json::to_string(&r)?, max_seq, reset));
        }

        let sid_val = params["sessionId"].clone();
        let mut sub_params = params;
        sub_params["tail"] = json!(0);
        let hist_params = json!({ "sessionId": sid_val, "limit": tail });
        let (sub_res, hist_res) = tokio::join!(
            rpc.call_raw("session.subscribe", sub_params),
            bulk.call_raw("session.history", hist_params),
        );
        let sub_raw = sub_res?;
        let mut sub: SubscribeRawEnvelope = serde_json::from_str(&sub_raw)?;
        let sub_ev_max = raw_events_max_seq(&sub.events);
        let info_last_seq = sub
            .info
            .as_deref()
            .and_then(|raw| serde_json::from_str::<InfoLastSeqOnly>(raw.get()).ok())
            .and_then(|i| i.last_seq);
        let anchor_opt = match info_last_seq {
            Some(ls) => Some(ls.max(sub_ev_max)),
            None if sub_ev_max > 0 => Some(sub_ev_max),
            None => None,
        };
        let mut sub_reset = sub.reset == Some(true);

        // Session genuinely has no persisted events at all.
        if sub.has_more == Some(false) && sub.events.is_empty() {
            return Ok((sub_raw, 0, sub_reset));
        }

        let mut refetch_anchor = anchor_opt.unwrap_or(0);
        let max_skew = (tail as i64).min(64);
        let mut skip_hist_parse = false;

        // Fast zero-parse 1-RTT splice when concurrent `session.history` matches `anchor_opt`,
        // or zero-parse forward-delta splice when only a small live delta arrived during subscribe.
        if let Ok(ref hist_raw) = hist_res {
            if let Some((events_slice, has_more, hist_max)) = split_history_fast(hist_raw) {
                if anchor_opt.is_none_or(|anchor| hist_max == anchor) {
                    let merged = build_merged_subscribe_json(&sub, events_slice, has_more, hist_max);
                    return Ok((merged, hist_max, sub_reset));
                }
                if let Some(anchor) = anchor_opt {
                    if hist_max > 0 && hist_max < anchor && (anchor - hist_max) <= max_skew {
                        // Already handling forward delta on the fast path: never fall through to parse
                        // `hist_raw` or re-send a duplicate `session.subscribe(sinceSeq: hist_max)` if the
                        // delta RPC fails, parse fails, or a destructive `cleared`/`rewound` invalidates it.
                        skip_hist_parse = true;
                        let delta_params = json!({ "sessionId": sid_val, "sinceSeq": hist_max });
                        if let Ok(delta_raw) = rpc.call_raw("session.subscribe", delta_params).await {
                            if let Ok(delta_env) = parse_json_offload::<SubscribeRawEnvelope>(delta_raw).await {
                                let (invalidated, append) = apply_delta_env_metadata(
                                    &mut sub,
                                    &mut sub_reset,
                                    &mut refetch_anchor,
                                    hist_max,
                                    delta_env,
                                );
                                if !invalidated {
                                    let final_max = append
                                        .last()
                                        .map(|e| raw_event_seq(e))
                                        .unwrap_or(hist_max)
                                        .max(hist_max);
                                    let merged = build_merged_subscribe_json_with_append(
                                        &sub,
                                        events_slice,
                                        &append,
                                        Some(has_more),
                                        final_max,
                                    );
                                    return Ok((merged, final_max, sub_reset));
                                }
                            }
                        }
                    } else if hist_max == 0 || hist_max.abs_diff(anchor) > (max_skew as u64) {
                        // Empty history or skew beyond `max_skew` would only be discarded after parsing;
                        // skip deserializing `hist_raw` and go straight to anchored refetch.
                        skip_hist_parse = true;
                    }
                }
            }
        }

        let mut merged = false;
        let mut final_max = sub_ev_max;
        if !skip_hist_parse {
            if let Ok(hist_raw) = hist_res {
                if let Ok(mut hist) = parse_json_offload::<HistoryRawEnvelope>(hist_raw).await {
                    let hist_max = raw_events_max_seq(&hist.events);
                    match anchor_opt {
                        None => {
                            sub.events = hist.events;
                            sub.has_more = Some(hist.has_more);
                            final_max = hist_max;
                            merged = true;
                        }
                        Some(anchor) if hist_max == anchor => {
                            sub.events = hist.events;
                            sub.has_more = Some(hist.has_more);
                            final_max = hist_max;
                            merged = true;
                        }
                        Some(anchor)
                            if hist_max > 0
                                && hist_max < anchor
                                && (anchor - hist_max) <= max_skew =>
                        {
                            let delta_params = json!({ "sessionId": sid_val, "sinceSeq": hist_max });
                            if let Ok(delta_raw) = rpc.call_raw("session.subscribe", delta_params).await {
                                if let Ok(delta_env) = parse_json_offload::<SubscribeRawEnvelope>(delta_raw).await {
                                    let (invalidated, append) = apply_delta_env_metadata(
                                        &mut sub,
                                        &mut sub_reset,
                                        &mut refetch_anchor,
                                        hist_max,
                                        delta_env,
                                    );
                                    if !invalidated {
                                        hist.events.extend(append);
                                        let tail_usize = tail as usize;
                                        if hist.events.len() > tail_usize {
                                            let drop_n = hist.events.len() - tail_usize;
                                            hist.events.drain(..drop_n);
                                            hist.has_more = true;
                                        }
                                        final_max = raw_events_max_seq(&hist.events);
                                        sub.events = hist.events;
                                        sub.has_more = Some(hist.has_more);
                                        merged = true;
                                    }
                                }
                            }
                        }
                        // Harmless live-append reverse skew (`hist_max > anchor`): trim trailing events `seq > anchor`
                        // in 1 RTT instead of discarding and re-downloading the entire history payload over SSH.
                        // Falls through to anchored refetch if any dropped event is `cleared`/`rewound` or `anchor` is missing.
                        Some(anchor)
                            if hist_max > anchor && (hist_max - anchor) <= max_skew =>
                        {
                            if let Some(trimmed_max) =
                                try_trim_safe_reverse_skew(&mut hist.events, anchor, max_skew)
                            {
                                sub.events = hist.events;
                                sub.has_more = Some(hist.has_more);
                                final_max = trimmed_max;
                                merged = true;
                            }
                        }
                        _ => {}
                    }
                }
            }
        }

        if !merged && (refetch_anchor > 0 || sub.has_more == Some(true)) {
            let hp = if refetch_anchor > 0 {
                json!({ "sessionId": sid_val, "beforeSeq": refetch_anchor + 1, "limit": tail })
            } else {
                json!({ "sessionId": sid_val, "limit": tail })
            };
            let h_raw = if bulk.is_closed() {
                rpc.call_raw("session.history", hp).await?
            } else {
                match bulk.call_raw("session.history", hp.clone()).await {
                    Err(_) if bulk.is_closed() => rpc.call_raw("session.history", hp).await?,
                    r => r?,
                }
            };
            if let Some((events_slice, has_more, hist_max)) = split_history_fast(&h_raw) {
                let out = build_merged_subscribe_json(&sub, events_slice, has_more, hist_max);
                return Ok((out, hist_max, sub_reset));
            }
            let h: HistoryRawEnvelope = parse_json_offload(h_raw).await?;
            final_max = raw_events_max_seq(&h.events);
            sub.events = h.events;
            sub.has_more = Some(h.has_more);
        }

        let reset = sub.reset == Some(true);
        Ok((serialize_subscribe_offload(sub).await?, final_max, reset))
    }

    pub(super) async fn subscribe(&self, c: &HostConn, rpc: &RpcConn, params: Value, peer_proto: u32) -> Result<Value> {
        let (raw, _, _) = self.subscribe_raw(c, rpc, params, peer_proto).await?;
        Ok(serde_json::from_str(&raw)?)
    }
}
