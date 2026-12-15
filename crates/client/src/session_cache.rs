//! Bounded local disk cache for remote structured chat sessions.
//!
//! Stores each cached session as a gzip-compressed JSON snapshot under
//! `<data_dir>/session-cache/<uuid>.json.gz` tracked by an atomic `index.json`.
//! Overwriting or evicting a session deletes its `.json.gz` file immediately so
//! disk space is reclaimed without database compaction lag.

use anyhow::{Context, Result};
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

pub const CACHE_SCHEMA_VERSION: u32 = 1;
const CACHE_DIR_NAME: &str = "session-cache";
const INDEX_FILE_NAME: &str = "index.json";
const ACCESS_FLUSH_INTERVAL_MS: u64 = 30_000;

fn default_schema_version() -> u32 {
    CACHE_SCHEMA_VERSION
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CachedSessionSnapshot {
    #[serde(default = "default_schema_version")]
    pub version: u32,
    pub host_id: String,
    pub session_id: String,
    #[serde(default)]
    pub events: Vec<Value>,
    #[serde(default)]
    pub user_messages: Vec<Value>,
    #[serde(default)]
    pub user_messages_loaded: bool,
    #[serde(default)]
    pub contiguous_seq: i64,
    #[serde(default)]
    pub clear_seq: i64,
    #[serde(default)]
    pub has_more: bool,
    #[serde(default)]
    pub cached_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SessionCacheStats {
    pub total_bytes: u64,
    pub session_count: usize,
    pub max_bytes: u64,
    pub max_mb: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct IndexEntry {
    host_id: String,
    session_id: String,
    file: String,
    compressed_bytes: u64,
    updated_at: u64,
    last_accessed_at: u64,
    #[serde(default)]
    contiguous_seq: i64,
    #[serde(default)]
    clear_seq: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct IndexFile {
    #[serde(default = "default_schema_version")]
    version: u32,
    #[serde(default)]
    entries: Vec<IndexEntry>,
}

struct CacheInner {
    dir: PathBuf,
    max_bytes: u64,
    entries: HashMap<(String, String), IndexEntry>,
    access_clock: u64,
    index_flushed_access: HashMap<(String, String), u64>,
    mutation_seq: u64,
    clear_epoch: u64,
    host_delete_epoch: HashMap<String, u64>,
    session_mutation_epoch: HashMap<(String, String), u64>,
}

pub struct SessionCache {
    inner: Mutex<CacheInner>,
}

fn is_safe_entry_file(name: &str) -> bool {
    !name.is_empty()
        && name.ends_with(".json.gz")
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
}

fn replace_file(tmp: &Path, dst: &Path) -> std::io::Result<()> {
    match std::fs::rename(tmp, dst) {
        Ok(()) => Ok(()),
        Err(first_err) => {
            if dst.exists() {
                let _ = std::fs::remove_file(dst);
                std::fs::rename(tmp, dst).or(Err(first_err))
            } else {
                Err(first_err)
            }
        }
    }
}

fn write_atomic(dst: &Path, bytes: &[u8]) -> Result<()> {
    let parent = dst.parent().context("missing cache parent directory")?;
    std::fs::create_dir_all(parent)?;
    let tmp = dst.with_extension(format!("tmp.{}", uuid::Uuid::new_v4().simple()));
    let write_res = (|| -> Result<()> {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.flush()?;
        drop(f);
        replace_file(&tmp, dst)?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    write_res
}

fn compress_snapshot(snap: &CachedSessionSnapshot) -> Result<Vec<u8>> {
    let json = serde_json::to_vec(snap)?;
    let mut enc = GzEncoder::new(Vec::with_capacity(json.len() / 3), Compression::fast());
    enc.write_all(&json)?;
    Ok(enc.finish()?)
}

fn decompress_snapshot(bytes: &[u8]) -> Result<CachedSessionSnapshot> {
    let mut dec = GzDecoder::new(bytes);
    let mut out = Vec::new();
    dec.read_to_end(&mut out)?;
    Ok(serde_json::from_slice(&out)?)
}

fn event_seq(v: &Value) -> i64 {
    v.get("seq").and_then(|s| s.as_i64()).unwrap_or(0)
}

fn normalize_events(events: Vec<Value>) -> Vec<Value> {
    let mut by_seq: HashMap<i64, Value> = HashMap::with_capacity(events.len());
    for ev in events {
        let seq = event_seq(&ev);
        if seq > 0 {
            by_seq.insert(seq, ev);
        }
    }
    let mut seqs: Vec<i64> = by_seq.keys().copied().collect();
    seqs.sort_unstable();
    seqs.into_iter().filter_map(|s| by_seq.remove(&s)).collect()
}

fn per_session_limit(max_bytes: u64) -> u64 {
    if max_bytes == 0 {
        return 0;
    }
    (max_bytes / 5).max(1)
}

impl CacheInner {
    fn tick(&mut self) -> u64 {
        let n = now_ms();
        self.access_clock = if n > self.access_clock { n } else { self.access_clock + 1 };
        self.access_clock
    }

    fn next_mutation(&mut self) -> u64 {
        self.mutation_seq += 1;
        self.mutation_seq
    }

    fn is_stale_put(
        &self,
        key: &(String, String),
        start_clear: u64,
        start_host_del: u64,
        start_sess: u64,
        clear_seq: i64,
        contiguous_seq: i64,
    ) -> bool {
        if self.clear_epoch != start_clear {
            return true;
        }
        if self.host_delete_epoch.get(&key.0).copied().unwrap_or(0) != start_host_del {
            return true;
        }
        if self.session_mutation_epoch.get(key).copied().unwrap_or(0) != start_sess {
            return true;
        }
        if let Some(existing) = self.entries.get(key) {
            if (clear_seq, contiguous_seq) < (existing.clear_seq, existing.contiguous_seq) {
                return true;
            }
        }
        false
    }

    fn total_bytes(&self) -> u64 {
        self.entries.values().map(|e| e.compressed_bytes).sum()
    }

    fn stats(&self) -> SessionCacheStats {
        SessionCacheStats {
            total_bytes: self.total_bytes(),
            session_count: self.entries.len(),
            max_bytes: self.max_bytes,
            max_mb: (self.max_bytes / (1024 * 1024)) as u32,
        }
    }

    fn save_index(&mut self) -> Result<()> {
        if self.entries.is_empty() && !self.dir.exists() {
            return Ok(());
        }
        std::fs::create_dir_all(&self.dir)?;
        let mut entries: Vec<IndexEntry> = self.entries.values().cloned().collect();
        entries.sort_by(|a, b| {
            a.last_accessed_at
                .cmp(&b.last_accessed_at)
                .then_with(|| a.host_id.cmp(&b.host_id))
                .then_with(|| a.session_id.cmp(&b.session_id))
        });
        let idx = IndexFile {
            version: CACHE_SCHEMA_VERSION,
            entries,
        };
        let bytes = serde_json::to_vec(&idx)?;
        write_atomic(&self.dir.join(INDEX_FILE_NAME), &bytes)?;
        self.index_flushed_access.clear();
        for (k, e) in &self.entries {
            self.index_flushed_access.insert(k.clone(), e.last_accessed_at);
        }
        Ok(())
    }

    fn remove_entry(&mut self, key: &(String, String)) -> bool {
        if let Some(entry) = self.entries.remove(key) {
            self.index_flushed_access.remove(key);
            let _ = std::fs::remove_file(self.dir.join(&entry.file));
            true
        } else {
            false
        }
    }

    fn prune_to_limit(&mut self, keep_key: Option<&(String, String)>) -> bool {
        if self.max_bytes == 0 {
            if self.entries.is_empty() {
                return false;
            }
            for entry in self.entries.values() {
                let _ = std::fs::remove_file(self.dir.join(&entry.file));
            }
            self.entries.clear();
            self.index_flushed_access.clear();
            return true;
        }
        let mut total = self.total_bytes();
        if total <= self.max_bytes {
            return false;
        }
        let mut candidates: Vec<((String, String), u64, u64, String)> = self
            .entries
            .iter()
            .filter(|(k, _)| keep_key != Some(*k))
            .map(|(k, e)| (k.clone(), e.last_accessed_at, e.updated_at, e.file.clone()))
            .collect();
        candidates.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.2.cmp(&b.2)).then_with(|| a.3.cmp(&b.3)));

        let mut changed = false;
        for (k, _, _, _) in candidates {
            if total <= self.max_bytes {
                break;
            }
            if let Some(removed) = self.entries.remove(&k) {
                self.index_flushed_access.remove(&k);
                total = total.saturating_sub(removed.compressed_bytes);
                let _ = std::fs::remove_file(self.dir.join(&removed.file));
                changed = true;
            }
        }
        changed
    }

    fn reconcile_on_open(&mut self) {
        if !self.dir.exists() {
            return;
        }
        let mut dirty = false;
        let idx_path = self.dir.join(INDEX_FILE_NAME);
        if let Ok(raw) = std::fs::read(&idx_path) {
            match serde_json::from_slice::<IndexFile>(&raw) {
                Ok(idx) if idx.version == CACHE_SCHEMA_VERSION => {
                    for entry in idx.entries {
                        if entry.host_id.is_empty()
                            || entry.session_id.is_empty()
                            || !is_safe_entry_file(&entry.file)
                        {
                            dirty = true;
                            continue;
                        }
                        let path = self.dir.join(&entry.file);
                        let Ok(meta) = std::fs::metadata(&path) else {
                            dirty = true;
                            continue;
                        };
                        if !meta.is_file() {
                            dirty = true;
                            continue;
                        }
                        let mut fixed = entry;
                        if fixed.compressed_bytes != meta.len() {
                            fixed.compressed_bytes = meta.len();
                            dirty = true;
                        }
                        if fixed.last_accessed_at > self.access_clock {
                            self.access_clock = fixed.last_accessed_at;
                        }
                        let key = (fixed.host_id.clone(), fixed.session_id.clone());
                        match self.entries.get(&key) {
                            Some(prev) if prev.updated_at >= fixed.updated_at => {
                                dirty = true;
                            }
                            _ => {
                                self.entries.insert(key, fixed);
                            }
                        }
                    }
                }
                _ => {
                    dirty = true;
                }
            }
        } else {
            dirty = true;
        }

        // Remove temporary and orphaned cache files so disk usage matches the index.
        let referenced: HashSet<String> = self.entries.values().map(|e| e.file.clone()).collect();
        if let Ok(read_dir) = std::fs::read_dir(&self.dir) {
            for item in read_dir.flatten() {
                let name = item.file_name().to_string_lossy().into_owned();
                if name == INDEX_FILE_NAME {
                    continue;
                }
                if name.contains(".tmp.") || (name.ends_with(".json.gz") && !referenced.contains(&name)) {
                    let _ = std::fs::remove_file(item.path());
                }
            }
        }

        if self.prune_to_limit(None) {
            dirty = true;
        }
        for (k, e) in &self.entries {
            self.index_flushed_access.insert(k.clone(), e.last_accessed_at);
        }
        if dirty {
            let _ = self.save_index();
        }
    }
}

impl SessionCache {
    pub fn open(data_dir: &Path, max_bytes: u64) -> Self {
        let mut inner = CacheInner {
            dir: data_dir.join(CACHE_DIR_NAME),
            max_bytes,
            entries: HashMap::new(),
            access_clock: 0,
            index_flushed_access: HashMap::new(),
            mutation_seq: 0,
            clear_epoch: 0,
            host_delete_epoch: HashMap::new(),
            session_mutation_epoch: HashMap::new(),
        };
        inner.reconcile_on_open();
        Self {
            inner: Mutex::new(inner),
        }
    }

    pub fn stats(&self) -> SessionCacheStats {
        self.inner.lock().unwrap().stats()
    }

    pub fn get(&self, host_id: &str, session_id: &str) -> Option<CachedSessionSnapshot> {
        let mut inner = self.inner.lock().unwrap();
        if inner.max_bytes == 0 || host_id.is_empty() || session_id.is_empty() {
            return None;
        }
        let key = (host_id.to_string(), session_id.to_string());
        let file = inner.entries.get(&key)?.file.clone();
        let path = inner.dir.join(&file);
        let raw = match std::fs::read(&path) {
            Ok(b) => b,
            Err(_) => {
                inner.remove_entry(&key);
                let _ = inner.save_index();
                return None;
            }
        };
        let mut snap = match decompress_snapshot(&raw) {
            Ok(s)
                if s.version == CACHE_SCHEMA_VERSION
                    && s.host_id == host_id
                    && s.session_id == session_id =>
            {
                s
            }
            _ => {
                inner.remove_entry(&key);
                let _ = inner.save_index();
                return None;
            }
        };
        crate::compat::normalize_events(&mut snap.events);
        let accessed = inner.tick();
        if let Some(entry) = inner.entries.get_mut(&key) {
            entry.last_accessed_at = accessed;
        }
        let last_flushed = inner.index_flushed_access.get(&key).copied().unwrap_or(0);
        if accessed.saturating_sub(last_flushed) >= ACCESS_FLUSH_INTERVAL_MS {
            let _ = inner.save_index();
        }
        Some(snap)
    }

    pub fn put(&self, snap: CachedSessionSnapshot) -> Result<SessionCacheStats> {
        self.put_inner(snap, || {})
    }

    fn put_inner<F: FnOnce()>(&self, mut snap: CachedSessionSnapshot, after_compress: F) -> Result<SessionCacheStats> {
        if snap.host_id.is_empty() || snap.session_id.is_empty() {
            return Ok(self.stats());
        }
        let key = (snap.host_id.clone(), snap.session_id.clone());
        let (max_bytes, start_clear, start_host_del, start_sess) = {
            let inner = self.inner.lock().unwrap();
            if inner.max_bytes == 0 {
                return Ok(inner.stats());
            }
            if let Some(existing) = inner.entries.get(&key) {
                if (snap.clear_seq, snap.contiguous_seq) < (existing.clear_seq, existing.contiguous_seq) {
                    return Ok(inner.stats());
                }
            }
            (
                inner.max_bytes,
                inner.clear_epoch,
                inner.host_delete_epoch.get(&key.0).copied().unwrap_or(0),
                inner.session_mutation_epoch.get(&key).copied().unwrap_or(0),
            )
        };

        snap.version = CACHE_SCHEMA_VERSION;
        snap.events = normalize_events(snap.events);
        snap.cached_at = now_ms();

        let cap = per_session_limit(max_bytes);
        let mut compressed = compress_snapshot(&snap)?;

        // Drop rebuildable prompt outline first so chat events are preserved whenever possible.
        if compressed.len() as u64 > cap && (!snap.user_messages.is_empty() || snap.user_messages_loaded) {
            snap.user_messages.clear();
            snap.user_messages_loaded = false;
            compressed = compress_snapshot(&snap)?;
        }

        // If still over the single-session cap, shrink oldest events so one oversized diff session never evicts others.
        while compressed.len() as u64 > cap && snap.events.len() > 1 {
            let len = snap.events.len();
            let ratio_keep = ((len as f64) * (cap as f64 / compressed.len() as f64) * 0.85).floor() as usize;
            let next_len = ratio_keep.clamp(1, len - 1);
            let drop_count = len - next_len;
            snap.events.drain(0..drop_count);
            snap.has_more = true;
            compressed = compress_snapshot(&snap)?;
        }

        after_compress();

        if compressed.len() as u64 > cap {
            let mut inner = self.inner.lock().unwrap();
            if !inner.is_stale_put(&key, start_clear, start_host_del, start_sess, snap.clear_seq, snap.contiguous_seq) {
                if inner.remove_entry(&key) {
                    let seq = inner.next_mutation();
                    inner.session_mutation_epoch.insert(key, seq);
                    let _ = inner.save_index();
                }
            }
            return Ok(inner.stats());
        }

        let mut inner = self.inner.lock().unwrap();
        // Reject stale writes if a clear, delete, or newer write occurred while compressing outside the lock.
        if inner.is_stale_put(&key, start_clear, start_host_del, start_sess, snap.clear_seq, snap.contiguous_seq) {
            return Ok(inner.stats());
        }
        // Re-check current budget under the lock in case settings changed while compressing.
        if inner.max_bytes == 0 || compressed.len() as u64 > per_session_limit(inner.max_bytes) {
            if inner.remove_entry(&key) {
                let seq = inner.next_mutation();
                inner.session_mutation_epoch.insert(key, seq);
                let _ = inner.save_index();
            }
            return Ok(inner.stats());
        }

        std::fs::create_dir_all(&inner.dir)?;
        let file = format!("{}.json.gz", uuid::Uuid::new_v4().simple());
        write_atomic(&inner.dir.join(&file), &compressed)?;

        let old_file = inner.entries.get(&key).map(|e| e.file.clone());
        let accessed = inner.tick();
        let seq = inner.next_mutation();
        inner.session_mutation_epoch.insert(key.clone(), seq);
        inner.entries.insert(
            key.clone(),
            IndexEntry {
                host_id: snap.host_id,
                session_id: snap.session_id,
                file,
                compressed_bytes: compressed.len() as u64,
                updated_at: snap.cached_at,
                last_accessed_at: accessed,
                contiguous_seq: snap.contiguous_seq,
                clear_seq: snap.clear_seq,
            },
        );
        if let Some(old) = old_file {
            let _ = std::fs::remove_file(inner.dir.join(old));
        }
        inner.prune_to_limit(Some(&key));
        inner.save_index()?;
        Ok(inner.stats())
    }

    pub fn delete_session(&self, host_id: &str, session_id: &str) -> Result<SessionCacheStats> {
        let mut inner = self.inner.lock().unwrap();
        let key = (host_id.to_string(), session_id.to_string());
        let seq = inner.next_mutation();
        inner.session_mutation_epoch.insert(key.clone(), seq);
        if inner.remove_entry(&key) {
            inner.save_index()?;
        }
        Ok(inner.stats())
    }

    pub fn delete_host(&self, host_id: &str) -> Result<SessionCacheStats> {
        let mut inner = self.inner.lock().unwrap();
        let seq = inner.next_mutation();
        inner.host_delete_epoch.insert(host_id.to_string(), seq);
        let keys: Vec<(String, String)> = inner
            .entries
            .keys()
            .filter(|(h, _)| h == host_id)
            .cloned()
            .collect();
        let mut changed = false;
        for key in keys {
            if inner.remove_entry(&key) {
                changed = true;
            }
        }
        if changed {
            inner.save_index()?;
        }
        Ok(inner.stats())
    }

    pub fn clear(&self) -> Result<SessionCacheStats> {
        let mut inner = self.inner.lock().unwrap();
        let seq = inner.next_mutation();
        inner.clear_epoch = seq;
        inner.host_delete_epoch.clear();
        inner.session_mutation_epoch.clear();
        for entry in inner.entries.values() {
            let _ = std::fs::remove_file(inner.dir.join(&entry.file));
        }
        inner.entries.clear();
        inner.index_flushed_access.clear();
        if inner.dir.exists() {
            if let Ok(read_dir) = std::fs::read_dir(&inner.dir) {
                for item in read_dir.flatten() {
                    let name = item.file_name().to_string_lossy().into_owned();
                    if name != INDEX_FILE_NAME {
                        let _ = std::fs::remove_file(item.path());
                    }
                }
            }
            inner.save_index()?;
        }
        Ok(inner.stats())
    }

    pub fn set_max_bytes(&self, max_bytes: u64) -> Result<SessionCacheStats> {
        let mut inner = self.inner.lock().unwrap();
        inner.max_bytes = max_bytes;
        if max_bytes == 0 {
            let seq = inner.next_mutation();
            inner.clear_epoch = seq;
            inner.host_delete_epoch.clear();
            inner.session_mutation_epoch.clear();
        }
        if inner.prune_to_limit(None) {
            inner.save_index()?;
        }
        Ok(inner.stats())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn make_snap(host_id: &str, session_id: &str, count: usize, payload_len: usize) -> CachedSessionSnapshot {
        // Use pseudo-random printable ASCII so gzip cannot collapse everything into a few bytes during cap tests.
        let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
        let events = (1..=count)
            .map(|i| {
                let mut text = String::with_capacity(payload_len);
                for _ in 0..payload_len {
                    state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                    let ch = (33 + ((state >> 32) % 90)) as u8 as char;
                    text.push(ch);
                }
                json!({
                    "kind": "assistant_text",
                    "seq": i as i64,
                    "ts": (i as u64) * 1000,
                    "id": format!("m-{i}"),
                    "text": text,
                })
            })
            .collect();
        CachedSessionSnapshot {
            version: CACHE_SCHEMA_VERSION,
            host_id: host_id.into(),
            session_id: session_id.into(),
            events,
            user_messages: vec![json!({ "seq": 1, "ts": 1000, "text": "hello", "images": 0 })],
            user_messages_loaded: true,
            contiguous_seq: count as i64,
            clear_seq: 0,
            has_more: false,
            cached_at: 0,
        }
    }

    #[test]
    fn roundtrip_persist_reopen_and_delete() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = SessionCache::open(tmp.path(), 10 * 1024 * 1024);

        let snap = make_snap("ssh-1", "s-1", 5, 128);
        let st = cache.put(snap).unwrap();
        assert_eq!(st.session_count, 1);
        assert!(st.total_bytes > 0);

        let loaded = cache.get("ssh-1", "s-1").expect("cache hit");
        assert_eq!(loaded.events.len(), 5);
        assert_eq!(loaded.contiguous_seq, 5);
        assert_eq!(loaded.user_messages.len(), 1);
        assert!(loaded.user_messages_loaded);

        // Reopen from disk should recover the exact entry and clean orphans
        let orphan = tmp.path().join(CACHE_DIR_NAME).join("orphan.json.gz");
        std::fs::write(&orphan, b"junk").unwrap();
        let reopened = SessionCache::open(tmp.path(), 10 * 1024 * 1024);
        assert!(!orphan.exists());
        assert_eq!(reopened.stats().session_count, 1);
        assert!(reopened.get("ssh-1", "s-1").is_some());

        let st_del = reopened.delete_session("ssh-1", "s-1").unwrap();
        assert_eq!(st_del.session_count, 0);
        assert_eq!(st_del.total_bytes, 0);
        assert!(reopened.get("ssh-1", "s-1").is_none());
    }

    #[test]
    fn per_session_cap_trims_oldest_events_and_sets_has_more() {
        let tmp = tempfile::tempdir().unwrap();
        // Total budget 50 KiB -> per-session cap 10 KiB
        let cache = SessionCache::open(tmp.path(), 50 * 1024);

        // 40 events * 1024 high-entropy bytes (~40 KiB compressed > 10 KiB cap)
        let snap = make_snap("ssh-1", "s-big", 40, 1024);
        let st = cache.put(snap).unwrap();
        assert_eq!(st.session_count, 1);
        assert!(st.total_bytes <= 10 * 1024);

        let loaded = cache.get("ssh-1", "s-big").unwrap();
        assert!(loaded.has_more);
        assert!(loaded.events.len() < 40);
        assert_eq!(loaded.contiguous_seq, 40);
        // Must keep the newest tail ending at seq 40
        assert_eq!(event_seq(loaded.events.last().unwrap()), 40);
    }

    #[test]
    fn lru_eviction_and_dynamic_limit_reduction() {
        let tmp = tempfile::tempdir().unwrap();
        // Total budget 20 KiB -> per-session cap 4 KiB; each 4x800 high-entropy snap is ~3.0 KiB compressed.
        let cache = SessionCache::open(tmp.path(), 20 * 1024);

        for i in 1..=6 {
            let snap = make_snap("ssh-1", &format!("s-{i}"), 4, 800);
            cache.put(snap).unwrap();
        }
        // Refresh s-3 so it becomes warmer than s-1/s-2/s-4, then push more entries to guarantee LRU eviction.
        assert!(cache.get("ssh-1", "s-3").is_some());
        for i in 7..=9 {
            cache.put(make_snap("ssh-1", &format!("s-{i}"), 4, 800)).unwrap();
        }

        let st = cache.stats();
        assert!(st.total_bytes <= 20 * 1024);
        assert!(st.session_count < 9);
        assert!(cache.get("ssh-1", "s-1").is_none());
        assert!(cache.get("ssh-1", "s-9").is_some());
        assert!(cache.get("ssh-1", "s-3").is_some());

        // Lowering limit to 8 KiB prunes immediately
        let st2 = cache.set_max_bytes(8 * 1024).unwrap();
        assert!(st2.total_bytes <= 8 * 1024);

        // Disabling (0 bytes) wipes everything immediately
        let st0 = cache.set_max_bytes(0).unwrap();
        assert_eq!(st0.session_count, 0);
        assert_eq!(st0.total_bytes, 0);
        assert!(cache.get("ssh-1", "s-9").is_none());
    }

    #[test]
    fn delete_host_and_corrupt_entry_self_heal() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = SessionCache::open(tmp.path(), 10 * 1024 * 1024);

        cache.put(make_snap("ssh-a", "s-1", 3, 64)).unwrap();
        cache.put(make_snap("ssh-a", "s-2", 3, 64)).unwrap();
        cache.put(make_snap("ssh-b", "s-1", 3, 64)).unwrap();

        let st = cache.delete_host("ssh-a").unwrap();
        assert_eq!(st.session_count, 1);
        assert!(cache.get("ssh-a", "s-1").is_none());
        assert!(cache.get("ssh-b", "s-1").is_some());

        // Corrupt the surviving file on disk -> get returns None and cleans up entry
        let dir = tmp.path().join(CACHE_DIR_NAME);
        for item in std::fs::read_dir(&dir).unwrap().flatten() {
            let name = item.file_name().to_string_lossy().into_owned();
            if name.ends_with(".json.gz") {
                std::fs::write(item.path(), b"not-gzip").unwrap();
            }
        }
        assert!(cache.get("ssh-b", "s-1").is_none());
        assert_eq!(cache.stats().session_count, 0);
    }

    #[test]
    fn put_drops_user_messages_before_trimming_events() {
        let tmp = tempfile::tempdir().unwrap();
        // Total budget 50 KiB -> per-session cap 10 KiB.
        let cache = SessionCache::open(tmp.path(), 50 * 1024);

        // 5 small events (~2 KiB compressed) + huge high-entropy user_messages (~14 KiB compressed).
        let mut snap = make_snap("ssh-1", "s-um", 5, 300);
        let mut state: u64 = 0x1234_5678_9abc_def0;
        snap.user_messages = (1..=20)
            .map(|i| {
                let mut text = String::with_capacity(800);
                for _ in 0..800 {
                    state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                    text.push((33 + ((state >> 32) % 90)) as u8 as char);
                }
                json!({ "seq": i, "ts": i * 1000, "text": text, "images": 0 })
            })
            .collect();
        snap.user_messages_loaded = true;

        cache.put(snap).unwrap();
        let loaded = cache.get("ssh-1", "s-um").expect("cache hit");
        // All 5 events must remain intact because user_messages was dropped first.
        assert_eq!(loaded.events.len(), 5);
        assert!(!loaded.has_more);
        assert!(loaded.user_messages.is_empty());
        assert!(!loaded.user_messages_loaded);
    }

    #[test]
    fn put_rejects_stale_write_across_concurrent_clear_delete_and_newer_put() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = SessionCache::open(tmp.path(), 10 * 1024 * 1024);

        // 1. Concurrent clear() while put is compressing -> stale put must not resurrect entry
        cache
            .put_inner(make_snap("ssh-1", "s-clear", 4, 64), || {
                cache.clear().unwrap();
            })
            .unwrap();
        assert!(cache.get("ssh-1", "s-clear").is_none());
        assert_eq!(cache.stats().session_count, 0);

        // 2. Concurrent delete_session() while first put is compressing -> must not resurrect entry
        cache
            .put_inner(make_snap("ssh-1", "s-del", 4, 64), || {
                cache.delete_session("ssh-1", "s-del").unwrap();
            })
            .unwrap();
        assert!(cache.get("ssh-1", "s-del").is_none());

        // 3. Concurrent delete_host() while put is compressing -> must not resurrect entry
        cache
            .put_inner(make_snap("ssh-drop", "s-1", 4, 64), || {
                cache.delete_host("ssh-drop").unwrap();
            })
            .unwrap();
        assert!(cache.get("ssh-drop", "s-1").is_none());

        // 4. Concurrent newer put() finishes while older put is compressing -> older put must not overwrite
        cache
            .put_inner(make_snap("ssh-1", "s-race", 3, 64), || {
                cache.put(make_snap("ssh-1", "s-race", 8, 64)).unwrap();
            })
            .unwrap();
        let kept = cache.get("ssh-1", "s-race").expect("newer entry preserved");
        assert_eq!(kept.contiguous_seq, 8);
        assert_eq!(kept.events.len(), 8);

        // 5. Even sequentially, a strictly older (clear_seq, contiguous_seq) snapshot cannot overwrite a newer one
        cache.put(make_snap("ssh-1", "s-race", 5, 64)).unwrap();
        assert_eq!(cache.get("ssh-1", "s-race").unwrap().contiguous_seq, 8);
    }
}
