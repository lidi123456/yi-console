//! The relay's persistent data (all in the `--data` directory):
//! - `relay-devices.json`: registered devices (public keys only)
//! - `relay-invites.json`: invite codes (hashes only)
//! - `relay-meta.json`: public address and certificate fingerprint, used by the command line to build invite links
//!
//! The running relay and commands such as `yi-relay invite / revoke` all read and write these files directly; they always reread before changing,
//! and write via temp file + rename. The relay checks for file changes every 5 seconds (revocation takes effect right away).

use anyhow::{anyhow, bail, Context, Result};
use yi_link::{auth, b64, unb64_32};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceRec {
    /// Ed25519 signing public key (base64url)
    pub pub_key: String,
    #[serde(default)]
    pub note: String,
    pub admitted_at: u64,
    /// How it was registered: invite:<invite id> / open
    #[serde(default)]
    pub via: String,
    /// Registered through a device-issued invite: id of the device that issued it
    #[serde(default)]
    pub invited_by: String,
    #[serde(default)]
    pub last_seen: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InviteRec {
    pub id: String,
    /// Hash of the invite code (base64url), see [`auth::invite_hash`]
    pub hash: String,
    pub created_at: u64,
    pub expires_at: u64,
    pub uses_left: u32,
    #[serde(default)]
    pub note: String,
    /// admin (generated on the server) or the id of the device that issued it
    pub by: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Meta {
    #[serde(default)]
    pub public_url: String,
    #[serde(default)]
    pub fp: String,
}

pub struct Store {
    dir: PathBuf,
    lock: std::sync::Mutex<()>,
}

struct StoreLockGuard<'a> {
    _mem: std::sync::MutexGuard<'a, ()>,
    file: std::fs::File,
}

impl Drop for StoreLockGuard<'_> {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

fn open_lock_file(dir: &Path) -> Result<std::fs::File> {
    let p = dir.join("relay.lock");
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(&p)
    }
    .with_context(|| format!("failed to open lock file {}", p.display()))?;
    #[cfg(not(unix))]
    let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(&p)
        .with_context(|| format!("failed to open lock file {}", p.display()))?;
    Ok(file)
}

fn read_json<T: for<'de> Deserialize<'de> + Default>(p: &Path) -> Result<T> {
    match std::fs::read_to_string(p) {
        Ok(s) => serde_json::from_str(&s).with_context(|| format!("failed to parse {}", p.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(e).with_context(|| format!("failed to read {}", p.display())),
    }
}

fn write_json<T: Serialize>(p: &Path, v: &T) -> Result<()> {
    use std::io::Write;
    let name = p
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| anyhow!("invalid path: {}", p.display()))?;
    let tmp = p.with_file_name(format!(".{name}.tmp.{}", yi_link::random_id()));
    let data = serde_json::to_string_pretty(v)?;
    let res = (|| -> Result<()> {
        #[cfg(unix)]
        let mut f = {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(&tmp)?
        };
        #[cfg(not(unix))]
        let mut f = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp)?;
        f.write_all(data.as_bytes())?;
        f.sync_all()?;
        drop(f);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        std::fs::rename(&tmp, p).with_context(|| format!("failed to write {}", p.display()))?;
        #[cfg(unix)]
        if let Some(parent) = p.parent() {
            if let Ok(dir) = std::fs::File::open(parent) {
                let _ = dir.sync_all();
            }
        }
        Ok(())
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

fn mtime_and_len(p: &Path) -> Option<(SystemTime, u64)> {
    let m = std::fs::metadata(p).ok()?;
    Some((m.modified().ok()?, m.len()))
}

impl Store {
    pub fn new(dir: &Path) -> Result<Store> {
        std::fs::create_dir_all(dir).with_context(|| format!("failed to create data directory {}", dir.display()))?;
        Ok(Store {
            dir: dir.to_path_buf(),
            lock: std::sync::Mutex::new(()),
        })
    }

    fn lock_shared(&self) -> Result<StoreLockGuard<'_>> {
        let mem = self.lock.lock().unwrap();
        let file = open_lock_file(&self.dir)?;
        file.lock_shared()
            .with_context(|| format!("failed to acquire shared lock on {}", self.dir.join("relay.lock").display()))?;
        Ok(StoreLockGuard { _mem: mem, file })
    }

    fn lock_exclusive(&self) -> Result<StoreLockGuard<'_>> {
        let mem = self.lock.lock().unwrap();
        let file = open_lock_file(&self.dir)?;
        file.lock()
            .with_context(|| format!("failed to acquire exclusive lock on {}", self.dir.join("relay.lock").display()))?;
        Ok(StoreLockGuard { _mem: mem, file })
    }

    fn devices_path(&self) -> PathBuf {
        self.dir.join("relay-devices.json")
    }

    #[cfg(test)]
    pub(crate) fn devices_file_path(&self) -> PathBuf {
        self.devices_path()
    }

    fn invites_path(&self) -> PathBuf {
        self.dir.join("relay-invites.json")
    }

    fn meta_path(&self) -> PathBuf {
        self.dir.join("relay-meta.json")
    }

    fn invites_unlocked(&self) -> Result<Vec<InviteRec>> {
        let mut v: Vec<InviteRec> = read_json(&self.invites_path())?;
        let t = now();
        v.retain(|i| i.expires_at > t && i.uses_left > 0);
        Ok(v)
    }

    pub fn devices(&self) -> Result<BTreeMap<String, DeviceRec>> {
        let _g = self.lock_shared()?;
        read_json(&self.devices_path())
    }

    pub fn devices_stamp(&self) -> Option<(SystemTime, u64)> {
        mtime_and_len(&self.devices_path())
    }

    /// device id -> signing public key
    pub fn device_keys(&self) -> Result<BTreeMap<String, [u8; 32]>> {
        Ok(self
            .devices()?
            .into_iter()
            .filter_map(|(id, d)| Some((id, unb64_32(&d.pub_key).ok()?)))
            .collect())
    }

    pub fn invites(&self) -> Result<Vec<InviteRec>> {
        let _g = self.lock_shared()?;
        self.invites_unlocked()
    }

    pub fn meta(&self) -> Result<Meta> {
        let _g = self.lock_shared()?;
        read_json(&self.meta_path())
    }

    pub fn save_meta(&self, m: &Meta) -> Result<()> {
        let _g = self.lock_exclusive()?;
        write_json(&self.meta_path(), m)
    }

    /// Generate an invite code; returns (record, plaintext invite code)
    pub fn create_invite(&self, ttl: u64, uses: u32, note: &str, by: &str) -> Result<(InviteRec, String)> {
        self.create_invite_capped(ttl, uses, note, by, None)
    }

    /// Generate an invite code while optionally capping active (unexpired, unconsumed)
    /// invites issued by `by`. Expired/consumed invites are pruned globally before checking
    /// the cap so stale entries neither exhaust the issuer's quota nor grow `relay-invites.json`.
    pub fn create_invite_capped(
        &self,
        ttl: u64,
        uses: u32,
        note: &str,
        by: &str,
        max_active_for_issuer: Option<usize>,
    ) -> Result<(InviteRec, String)> {
        if uses == 0 {
            bail!("uses must be at least 1");
        }
        let _g = self.lock_exclusive()?;
        let raw: Vec<InviteRec> = read_json(&self.invites_path())?;
        let raw_len = raw.len();
        let t = now();
        let mut all: Vec<InviteRec> = raw
            .into_iter()
            .filter(|i| i.expires_at > t && i.uses_left > 0)
            .collect();
        if let Some(cap) = max_active_for_issuer {
            let active_for_issuer = all.iter().filter(|i| i.by == by).count();
            if active_for_issuer >= cap {
                if all.len() != raw_len {
                    let _ = write_json(&self.invites_path(), &all);
                }
                bail!(
                    "active invite limit reached ({cap} active invites per device); wait for existing invites to be used or expire"
                );
            }
        }
        let code = yi_link::hex(&yi_link::random_bytes::<16>());
        let rec = InviteRec {
            id: yi_link::hex(&yi_link::random_bytes::<3>()),
            hash: b64(&auth::invite_hash(&code)),
            created_at: t,
            expires_at: t.saturating_add(ttl),
            uses_left: uses,
            note: note.to_string(),
            by: by.to_string(),
        };
        all.push(rec.clone());
        write_json(&self.invites_path(), &all)?;
        Ok((rec, code))
    }

    /// Use up one invite; returns None if invalid, expired or used up
    pub fn consume_invite(&self, code: &str) -> Result<Option<InviteRec>> {
        let _g = self.lock_exclusive()?;
        let h = auth::invite_hash(code);
        let mut all = self.invites_unlocked()?;
        let mut found = None;
        for (i, rec) in all.iter().enumerate() {
            if unb64_32(&rec.hash).map(|x| yi_link::ct_eq(&x, &h)).unwrap_or(false) {
                found = Some(i);
            }
        }
        let Some(i) = found else { return Ok(None) };
        let rec = all[i].clone();
        all[i].uses_left -= 1;
        all.retain(|r| r.uses_left > 0);
        write_json(&self.invites_path(), &all)?;
        Ok(Some(rec))
    }

    pub fn revoke_invite(&self, id: &str) -> Result<bool> {
        let _g = self.lock_exclusive()?;
        let mut all = self.invites_unlocked()?;
        let n = all.len();
        all.retain(|r| r.id != id);
        if all.len() == n {
            return Ok(false);
        }
        write_json(&self.invites_path(), &all)?;
        Ok(true)
    }

    fn admit_unlocked(&self, device: &str, pub_key: &[u8; 32], via: &str, invited_by: &str, note: &str) -> Result<()> {
        let mut all: BTreeMap<String, DeviceRec> = read_json(&self.devices_path())?;
        let t = now();
        all.insert(
            device.to_string(),
            DeviceRec {
                pub_key: b64(pub_key),
                note: note.to_string(),
                admitted_at: t,
                via: via.to_string(),
                invited_by: invited_by.to_string(),
                last_seen: t,
            },
        );
        write_json(&self.devices_path(), &all)
    }

    /// Atomically admit a device and consume any supplied invite under a single store lock.
    /// Reads both stores and persists `devices.json` before mutating `invites.json` so a
    /// device-store failure never burns an invite.
    pub fn admit_with_invite(
        &self,
        device: &str,
        pub_key: &[u8; 32],
        invite: Option<&str>,
        open: bool,
        note: &str,
    ) -> Result<Option<(String, String)>> {
        let _g = self.lock_exclusive()?;
        let mut all_invites = self.invites_unlocked()?;
        let mut found_idx = None;
        let (via, invited_by) = match invite {
            Some(code) if !code.is_empty() => {
                let h = auth::invite_hash(code);
                for (i, rec) in all_invites.iter().enumerate() {
                    if unb64_32(&rec.hash).map(|x| yi_link::ct_eq(&x, &h)).unwrap_or(false) {
                        found_idx = Some(i);
                    }
                }
                if let Some(i) = found_idx {
                    let rec = &all_invites[i];
                    let by = if rec.by == "admin" { String::new() } else { rec.by.clone() };
                    (format!("invite:{}", rec.id), by)
                } else if open {
                    ("open".to_string(), String::new())
                } else {
                    return Ok(None);
                }
            }
            _ if open => ("open".to_string(), String::new()),
            _ => return Ok(None),
        };

        self.admit_unlocked(device, pub_key, &via, &invited_by, note)?;
        if let Some(i) = found_idx {
            all_invites[i].uses_left -= 1;
            all_invites.retain(|r| r.uses_left > 0);
            write_json(&self.invites_path(), &all_invites)?;
        }
        Ok(Some((via, invited_by)))
    }

    pub fn admit(&self, device: &str, pub_key: &[u8; 32], via: &str, invited_by: &str, note: &str) -> Result<()> {
        let _g = self.lock_exclusive()?;
        self.admit_unlocked(device, pub_key, via, invited_by, note)
    }

    pub fn touch(&self, device: &str) -> Result<()> {
        let _g = self.lock_exclusive()?;
        let mut all: BTreeMap<String, DeviceRec> = read_json(&self.devices_path())?;
        if let Some(d) = all.get_mut(device) {
            d.last_seen = now();
            write_json(&self.devices_path(), &all)?;
        }
        Ok(())
    }

    /// Revoke a device; with `cascade`, also devices registered through invites it issued (recursively). Returns the revoked ids
    pub fn revoke(&self, device: &str, cascade: bool) -> Result<Vec<String>> {
        let _g = self.lock_exclusive()?;
        let mut all: BTreeMap<String, DeviceRec> = read_json(&self.devices_path())?;
        if !all.contains_key(device) {
            return Err(anyhow!("device not found: {device}"));
        }
        let mut gone = vec![device.to_string()];
        let mut i = 0;
        while cascade && i < gone.len() {
            let parent = gone[i].clone();
            for (id, d) in &all {
                if d.invited_by == parent && !gone.contains(id) {
                    gone.push(id.clone());
                }
            }
            i += 1;
        }
        all.retain(|id, _| !gone.contains(id));
        write_json(&self.devices_path(), &all)?;
        // Unused invites issued by revoked devices are voided too
        let mut inv = self.invites_unlocked()?;
        inv.retain(|r| !gone.contains(&r.by));
        write_json(&self.invites_path(), &inv)?;
        Ok(gone)
    }
}

/// 24h / 10m / 7d / 3600 (seconds)
pub fn parse_ttl(s: &str) -> Result<u64> {
    let s = s.trim();
    let (num, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len()));
    let n: u64 = num.parse().map_err(|_| anyhow!("invalid duration format: {s} (e.g. 24h, 10m, 7d)"))?;
    let mul = match unit {
        "" | "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86400,
        _ => bail!("invalid duration format: {s} (e.g. 24h, 10m, 7d)"),
    };
    Ok(n * mul)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> Store {
        let d = std::env::temp_dir().join(format!("yi-relay-test-{}", yi_link::random_id()));
        Store::new(&d).unwrap()
    }

    #[test]
    fn invites_are_single_use() {
        let s = tmp();
        let (_, code) = s.create_invite(600, 1, "", "admin").unwrap();
        assert!(s.consume_invite("wrong").unwrap().is_none());
        assert!(s.consume_invite(&code).unwrap().is_some());
        assert!(s.consume_invite(&code).unwrap().is_none());
        let (_, code) = s.create_invite(600, 2, "", "admin").unwrap();
        assert!(s.consume_invite(&code).unwrap().is_some());
        assert!(s.consume_invite(&code).unwrap().is_some());
        assert!(s.consume_invite(&code).unwrap().is_none());
        let (_, code) = s.create_invite(0, 1, "", "admin").unwrap();
        assert!(s.consume_invite(&code).unwrap().is_none(), "expired invite");
        let (rec, code) = s.create_invite(600, 1, "", "admin").unwrap();
        assert!(s.revoke_invite(&rec.id).unwrap());
        assert!(s.consume_invite(&code).unwrap().is_none());
        // The file never stores plaintext
        let raw = std::fs::read_to_string(s.invites_path()).unwrap_or_default();
        assert!(!raw.contains(&code));
    }

    #[test]
    fn revoke_cascade() {
        let s = tmp();
        s.admit("a", &[1; 32], "invite:x", "", "").unwrap();
        s.admit("b", &[2; 32], "invite:y", "a", "").unwrap();
        s.admit("c", &[3; 32], "invite:z", "b", "").unwrap();
        s.admit("d", &[4; 32], "invite:w", "", "").unwrap();
        s.create_invite(600, 1, "", "b").unwrap();
        assert_eq!(s.revoke("a", false).unwrap(), vec!["a"]);
        s.admit("a", &[1; 32], "invite:x", "", "").unwrap();
        let mut gone = s.revoke("a", true).unwrap();
        gone.sort();
        assert_eq!(gone, vec!["a", "b", "c"]);
        assert_eq!(s.devices().unwrap().keys().cloned().collect::<Vec<_>>(), vec!["d"]);
        assert!(s.invites().unwrap().is_empty());
        assert!(s.revoke("zzz", false).is_err());
    }

    #[test]
    fn ttl() {
        assert_eq!(parse_ttl("24h").unwrap(), 86400);
        assert_eq!(parse_ttl("10m").unwrap(), 600);
        assert_eq!(parse_ttl("90").unwrap(), 90);
        assert!(parse_ttl("1y").is_err());
    }

    #[test]
    fn concurrent_store_mutations_do_not_lose_updates() {
        let d = std::env::temp_dir().join(format!("yi-relay-conc-{}", yi_link::random_id()));
        let threads = 6usize;
        let per_thread = 6usize;
        std::thread::scope(|scope| {
            for t in 0..threads {
                let dir = d.clone();
                scope.spawn(move || {
                    let s = Store::new(&dir).unwrap();
                    for j in 0..per_thread {
                        let id = format!("dev-{t}-{j}");
                        s.admit(&id, &[((t * 16 + j) as u8); 32], "open", "", "").unwrap();
                        s.create_invite(600, 1, &id, "admin").unwrap();
                        s.touch(&id).unwrap();
                    }
                });
            }
        });
        let s = Store::new(&d).unwrap();
        assert_eq!(s.devices().unwrap().len(), threads * per_thread);
        assert_eq!(s.invites().unwrap().len(), threads * per_thread);
        let leftovers: Vec<_> = std::fs::read_dir(&d)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn corrupted_devices_json_fails_closed() {
        let s = tmp();
        s.admit("dev-ok", &[7; 32], "open", "", "").unwrap();
        let broken = "{broken json";
        std::fs::write(s.devices_path(), broken).unwrap();
        assert!(s.devices().is_err());
        assert!(s.device_keys().is_err());
        assert!(s.admit("dev-new", &[8; 32], "open", "", "").is_err());
        assert!(s.touch("dev-ok").is_err());
        assert_eq!(std::fs::read_to_string(s.devices_path()).unwrap(), broken);
    }

    #[test]
    fn admit_with_invite_preserves_invite_when_devices_file_corrupt() {
        let s = tmp();
        let (rec, code) = s.create_invite(600, 1, "one-shot", "admin").unwrap();
        let broken = "{broken json";
        std::fs::write(s.devices_path(), broken).unwrap();

        assert!(s.admit_with_invite("dev-new", &[9; 32], Some(&code), false, "").is_err());
        let invites = s.invites().unwrap();
        assert_eq!(invites.len(), 1);
        assert_eq!(invites[0].id, rec.id);
        assert_eq!(invites[0].uses_left, 1);

        // Once devices.json is healthy again, the unconsumed invite still admits the device once.
        std::fs::write(s.devices_path(), "{}").unwrap();
        let res = s.admit_with_invite("dev-new", &[9; 32], Some(&code), false, "").unwrap();
        assert_eq!(res, Some((format!("invite:{}", rec.id), String::new())));
        assert!(s.invites().unwrap().is_empty());
        assert!(s.devices().unwrap().contains_key("dev-new"));
    }

    #[test]
    fn create_invite_capped_enforces_per_device_limit_and_prunes_expired() {
        let s = tmp();
        // Seed expired invites for dev-a and dev-other; they must be pruned before enforcing the cap.
        s.create_invite(0, 1, "expired-a", "dev-a").unwrap();
        s.create_invite(0, 1, "expired-other", "dev-other").unwrap();

        let mut codes = Vec::new();
        for _ in 0..3 {
            let (_, code) = s.create_invite_capped(600, 1, "", "dev-a", Some(3)).unwrap();
            codes.push(code);
        }

        // Hitting the cap fails cleanly without growing relay-invites.json.
        let err = s.create_invite_capped(600, 1, "", "dev-a", Some(3)).unwrap_err();
        assert!(err.to_string().contains("limit"), "{err}");

        // Expired entries were pruned and another device keeps its own independent quota.
        let raw: Vec<InviteRec> = read_json(&s.invites_path()).unwrap();
        assert_eq!(raw.len(), 3);
        let (_, code_b) = s.create_invite_capped(600, 1, "", "dev-b", Some(3)).unwrap();
        assert!(!code_b.is_empty());

        // Consuming one of dev-a's invites frees exactly one slot.
        assert!(s.consume_invite(&codes[0]).unwrap().is_some());
        s.create_invite_capped(600, 1, "", "dev-a", Some(3)).unwrap();
        assert!(s.create_invite_capped(600, 1, "", "dev-a", Some(3)).is_err());

        // Even when at cap, newly expired entries on disk are pruned before rejecting.
        s.create_invite(0, 1, "stale-after", "dev-a").unwrap();
        assert!(s.create_invite_capped(600, 1, "", "dev-a", Some(3)).is_err());
        let raw_after: Vec<InviteRec> = read_json(&s.invites_path()).unwrap();
        assert_eq!(raw_after.len(), 4); // 3 active for dev-a + 1 active for dev-b
    }
}
