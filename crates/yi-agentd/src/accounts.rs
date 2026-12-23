//! Multi-account store, credential snapshots, launch env resolution, and failover selection.
//!
//! Credentials live strictly host-side under `<YI_CONSOLE_HOME>/accounts.json` (`0o600`) and
//! `<YI_CONSOLE_HOME>/accounts/<agent>/<id>/`.
//! - Isolated accounts run with per-profile env vars / config dirs so multiple sessions run
//!   concurrently with different accounts.
//! - `HostActive` accounts capture and atomically swap host credential files, SQLite rows, and
//!   OS keyring snapshots under `host_lock` with rollback and `host_epoch` optimistic concurrency.
//!
//! Architecture invariant: this core module contains zero concrete agent branches or names.
//! Every agent-specific behavior is dispatched via `AgentRegistry` -> `AgentAccountDriver`.

use crate::agents::{AgentAccountDriver, AgentRegistry};
use crate::keyring::{self, KeyringEntry};
use anyhow::{bail, Result};
use base64::Engine;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use yi_proto::{
    error_codes, AccountAuthKind, AccountIdentity, AccountIsolation, AccountProfileView,
    AccountState, AgentId, ApiKeyConfig, AppError, ErrorDetail, ToolAccountsSummary,
    ToolNativeStatus,
};

pub const REDACTED: &str = "********";
const FILE_VERSION: u32 = 1;

pub(crate) fn err_account_not_found(id: &str) -> AppError {
    AppError::coded(
        error_codes::NOT_FOUND,
        "account.notFound",
        format!("Account {id} not found"),
    )
    .param("id", id)
}

pub(crate) fn err_tool_unsupported() -> AppError {
    AppError::unsupported(
        "account.toolUnsupported",
        "This tool does not support account management",
    )
}

fn err_detail(e: &anyhow::Error) -> Option<ErrorDetail> {
    e.chain()
        .find_map(|c| c.downcast_ref::<AppError>())
        .and_then(|a| a.detail.clone())
}

fn is_dir_link(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        meta.file_type().is_symlink()
            || (meta.file_type().is_dir()
                && (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0))
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

fn link_dir(src: &Path, dst: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(src, dst)
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};
        let dst_s = dst.to_string_lossy().to_string();
        let src_s = src.to_string_lossy().to_string();
        let st = Command::new("cmd")
            .args(["/C", "mklink", "/J", &dst_s, &src_s])
            .creation_flags(0x0800_0000)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        if st.success() {
            Ok(())
        } else {
            Err(std::io::Error::new(
                std::io::ErrorKind::Other,
                "mklink failed",
            ))
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (src, dst);
        Ok(())
    }
}

fn unlink_dir_link(p: &Path) {
    let Ok(meta) = std::fs::symlink_metadata(p) else {
        return;
    };
    if !is_dir_link(&meta) {
        return;
    }
    #[cfg(windows)]
    {
        let _ = std::fs::remove_dir(p);
    }
    #[cfg(not(windows))]
    {
        let _ = std::fs::remove_file(p);
    }
}

/// Share host `skills/` and `commands/` with isolated config-dir profiles via directory
/// symlinks/junctions so multi-account sessions keep custom host skills.
pub fn sync_host_skill_links(host_config_dir: &Path, isolated_dir: &Path) {
    if !host_config_dir.exists() {
        return;
    }
    if let (Ok(a), Ok(b)) = (
        std::fs::canonicalize(host_config_dir),
        std::fs::canonicalize(isolated_dir),
    ) {
        if a == b {
            return;
        }
    }
    if std::fs::create_dir_all(isolated_dir).is_err() {
        return;
    }
    for sub in ["skills", "commands"] {
        let src = host_config_dir.join(sub);
        let dst = isolated_dir.join(sub);
        if src.is_dir() {
            match std::fs::symlink_metadata(&dst) {
                Err(_) => {
                    let _ = link_dir(&src, &dst);
                }
                Ok(meta) if is_dir_link(&meta) => {
                    let same_target = std::fs::canonicalize(&dst)
                        .and_then(|d| std::fs::canonicalize(&src).map(|s| d == s))
                        .unwrap_or(false);
                    if !same_target || !dst.is_dir() {
                        unlink_dir_link(&dst);
                        if std::fs::symlink_metadata(&dst).is_err() {
                            let _ = link_dir(&src, &dst);
                        }
                    }
                }
                Ok(_) => {}
            }
        } else if std::fs::symlink_metadata(&dst).is_ok_and(|m| is_dir_link(&m)) && !dst.exists() {
            unlink_dir_link(&dst);
        }
    }
}

/// Capability flags describing supported auth/login flows for an account-capable agent.
#[derive(Debug, Clone, Copy)]
pub struct AccountDriverCapabilities {
    pub oauth_isolation: AccountIsolation,
    pub supports_oauth: bool,
    pub supports_api_key: bool,
    pub supports_device_auth: bool,
    pub supports_interactive_login: bool,
}

impl Default for AccountDriverCapabilities {
    fn default() -> Self {
        Self {
            oauth_isolation: AccountIsolation::HostActive,
            supports_oauth: false,
            supports_api_key: false,
            supports_device_auth: false,
            supports_interactive_login: false,
        }
    }
}

/// Per-agent launch environment spec returned by `AgentAccountDriver::resolve_launch`.
#[derive(Debug, Clone, Default)]
pub struct AccountLaunchSpec {
    pub env: BTreeMap<String, String>,
    pub env_unset: Vec<String>,
    pub data_dir: Option<PathBuf>,
    pub auth_method: Option<String>,
    pub extra_fingerprint: Option<String>,
}

/// Captured native login outcome returned by `AgentAccountDriver::capture_host`.
#[derive(Debug, Clone)]
pub struct CapturedAccount {
    pub auth_kind: AccountAuthKind,
    pub identity: AccountIdentity,
    pub api_config: Option<ApiKeyConfig>,
    pub snapshot: Option<SnapshotBundle>,
    pub set_active: bool,
}

/// Process transport used by an in-app login command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginTransport {
    Piped,
    Pty,
}

/// Login command specification returned by `AgentAccountDriver::login_command`.
#[derive(Debug, Clone)]
pub struct LoginCommandSpec {
    pub args: Vec<String>,
    pub transport: LoginTransport,
    pub env_set: Vec<(String, String)>,
    pub env_unset: Vec<String>,
}

/// Entry stored under `AccountsFile.tools[agent_key]`.
/// Unknown or future-schema buckets are preserved verbatim as `Raw` on save.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
enum StoredAgentBucket {
    Known(ToolAccountsData),
    Raw(serde_json::Value),
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AccountsFile {
    #[serde(default = "default_version")]
    version: u32,
    #[serde(default)]
    tools: BTreeMap<String, StoredAgentBucket>,
    #[serde(flatten)]
    extra: BTreeMap<String, serde_json::Value>,
}

impl AccountsFile {
    fn bucket(&self, agent_key: &str) -> Option<&ToolAccountsData> {
        match self.tools.get(agent_key) {
            Some(StoredAgentBucket::Known(td)) => Some(td),
            _ => None,
        }
    }

    fn bucket_mut(&mut self, agent_key: &str) -> Option<&mut ToolAccountsData> {
        match self.tools.get_mut(agent_key) {
            Some(StoredAgentBucket::Known(td)) => Some(td),
            _ => None,
        }
    }

    fn bucket_or_default(&mut self, agent_key: &str) -> &mut ToolAccountsData {
        let entry = self
            .tools
            .entry(agent_key.to_string())
            .or_insert_with(|| StoredAgentBucket::Known(ToolAccountsData::default()));
        if !matches!(entry, StoredAgentBucket::Known(_)) {
            *entry = StoredAgentBucket::Known(ToolAccountsData::default());
        }
        match entry {
            StoredAgentBucket::Known(td) => td,
            StoredAgentBucket::Raw(_) => unreachable!(),
        }
    }
}

fn default_version() -> u32 {
    FILE_VERSION
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolAccountsData {
    #[serde(default = "yes")]
    pub auto_failover: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_account_id: Option<String>,
    #[serde(default)]
    pub accounts: Vec<StoredAccount>,
    /// Preserve unknown top-level per-agent bucket fields written by newer daemon versions.
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

fn yes() -> bool {
    true
}

impl Default for ToolAccountsData {
    fn default() -> Self {
        Self {
            auto_failover: true,
            active_account_id: None,
            accounts: Vec::new(),
            extra: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct StoredAccount {
    pub id: String,
    pub agent: AgentId,
    pub label: String,
    pub auth_kind: AccountAuthKind,
    pub allow_auto_failover: bool,
    pub priority: i32,
    pub identity: AccountIdentity,
    pub api_config: Option<ApiKeyConfig>,
    pub updated_at: i64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct StoredAccountOut<'a> {
    id: &'a str,
    agent: &'a str,
    tool: &'a str,
    label: &'a str,
    auth_kind: AccountAuthKind,
    allow_auto_failover: bool,
    priority: i32,
    identity: &'a AccountIdentity,
    #[serde(skip_serializing_if = "Option::is_none")]
    api_config: &'a Option<ApiKeyConfig>,
    updated_at: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredAccountIn {
    id: String,
    #[serde(default)]
    agent: Option<String>,
    #[serde(default)]
    tool: Option<String>,
    label: String,
    auth_kind: AccountAuthKind,
    #[serde(default)]
    allow_auto_failover: bool,
    #[serde(default)]
    priority: i32,
    #[serde(default)]
    identity: AccountIdentity,
    #[serde(default)]
    api_config: Option<ApiKeyConfig>,
    #[serde(default)]
    updated_at: i64,
}

impl Serialize for StoredAccount {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        let out = StoredAccountOut {
            id: &self.id,
            agent: self.agent.as_str(),
            tool: self.agent.to_legacy_pair().0,
            label: &self.label,
            auth_kind: self.auth_kind,
            allow_auto_failover: self.allow_auto_failover,
            priority: self.priority,
            identity: &self.identity,
            api_config: &self.api_config,
            updated_at: self.updated_at,
        };
        out.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for StoredAccount {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let raw = StoredAccountIn::deserialize(deserializer)?;
        let agent_str = raw
            .agent
            .as_deref()
            .or(raw.tool.as_deref())
            .ok_or_else(|| serde::de::Error::missing_field("agent"))?;
        let agent = AgentId::try_new(agent_str).map_err(serde::de::Error::custom)?;
        Ok(Self {
            id: raw.id,
            agent,
            label: raw.label,
            auth_kind: raw.auth_kind,
            allow_auto_failover: raw.allow_auto_failover,
            priority: raw.priority,
            identity: raw.identity,
            api_config: raw.api_config,
            updated_at: raw.updated_at,
        })
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotBundle {
    /// Paths relative to the host home directory -> base64 raw bytes.
    #[serde(default)]
    pub files: BTreeMap<String, String>,
    #[serde(default)]
    pub keyring: Vec<KeyringEntry>,
    /// Isolated home files relative to the profile's `home/` dir (used for cross-host sync).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub profile_files: BTreeMap<String, String>,
    /// Login rows of an agent that keeps them in SQLite.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub db_rows: Vec<DbRow>,
}

/// One row of `table` (`key` -> `value`); TEXT values in `text`, BLOB values base64 in `blob`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DbRow {
    pub table: String,
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blob: Option<String>,
}

impl SnapshotBundle {
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
            && self.keyring.is_empty()
            && self.profile_files.is_empty()
            && self.db_rows.is_empty()
    }

    /// Decode the first file entry whose relative path ends with `rel_suffix`.
    pub fn decode_file(&self, rel_suffix: &str) -> Option<Vec<u8>> {
        self.files
            .iter()
            .find(|(k, _)| k.ends_with(rel_suffix))
            .and_then(|(_, b64)| base64::engine::general_purpose::STANDARD.decode(b64).ok())
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedAccount {
    pub id: String,
    pub label: String,
    pub auth_kind: AccountAuthKind,
    pub isolation: AccountIsolation,
    pub identity: AccountIdentity,
    pub env: BTreeMap<String, String>,
    pub env_unset: Vec<String>,
    pub data_dir: Option<PathBuf>,
    pub auth_method: Option<String>,
    pub fingerprint: String,
}

#[derive(Debug, Clone)]
pub struct SaveAccountRequest {
    pub agent: AgentId,
    pub id: Option<String>,
    pub label: Option<String>,
    pub auth_kind: Option<AccountAuthKind>,
    pub allow_auto_failover: Option<bool>,
    pub priority: Option<i32>,
    pub api_config: Option<ApiKeyConfig>,
    pub verified_identity: Option<AccountIdentity>,
    pub activate: bool,
}

impl SaveAccountRequest {
    pub fn for_agent(agent: AgentId) -> Self {
        Self {
            agent,
            id: None,
            label: None,
            auth_kind: None,
            allow_auto_failover: None,
            priority: None,
            api_config: None,
            verified_identity: None,
            activate: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ActivateOutcome {
    pub account: AccountProfileView,
    pub host_switched: bool,
}

/// Token proving the caller holds `AccountManager::host_lock`.
/// Exposes controlled host snapshot read/write primitives that maintain `host_epoch`.
pub struct HostLockGuard<'a> {
    mgr: &'a AccountManager,
    _guard: MutexGuard<'a, ()>,
}

impl<'a> HostLockGuard<'a> {
    pub fn take_snapshot<D: AgentAccountDriver + ?Sized>(
        &self,
        driver: &D,
    ) -> Result<SnapshotBundle> {
        self.mgr.take_host_snapshot_unlocked(driver)
    }

    pub fn restore_snapshot<D: AgentAccountDriver + ?Sized>(
        &self,
        agent: &AgentId,
        driver: &D,
        snap: &SnapshotBundle,
    ) -> Result<()> {
        self.mgr.restore_host_snapshot_unlocked(agent, driver, snap)
    }
}

pub struct AccountManager {
    agents: Arc<AgentRegistry>,
    base_dir: PathBuf,
    home_dir: PathBuf,
    data: Mutex<AccountsFile>,
    runtime: Mutex<HashMap<(AgentId, String), (AccountState, Option<String>, Option<ErrorDetail>)>>,
    host_lock: Mutex<()>,
    /// Per agent, bumped before and after every write of the host's live credentials: a reader that saw the same
    /// value before and after knows they weren't replaced meanwhile.
    host_epoch: Mutex<HashMap<AgentId, u64>>,
    /// Accounts whose snapshots were already scanned for identity backfill in this manager instance.
    tried_backfill: Mutex<HashSet<(AgentId, String)>>,
    /// Host environment as seen by tests (None: the real one, `tools::host_env_var`).
    test_env: Mutex<Option<HashMap<String, String>>>,
}

impl AccountManager {
    pub fn new(agents: Arc<AgentRegistry>) -> Self {
        Self::with_dirs(agents, crate::paths::base_dir(), crate::paths::home())
    }

    pub fn with_dirs(agents: Arc<AgentRegistry>, base_dir: PathBuf, home_dir: PathBuf) -> Self {
        let path = base_dir.join("accounts.json");
        let data: AccountsFile = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        Self {
            agents,
            base_dir,
            home_dir,
            data: Mutex::new(data),
            runtime: Mutex::new(HashMap::new()),
            host_lock: Mutex::new(()),
            host_epoch: Mutex::new(HashMap::new()),
            tried_backfill: Mutex::new(HashSet::new()),
            test_env: Mutex::new(None),
        }
    }

    pub fn agents(&self) -> &Arc<AgentRegistry> {
        &self.agents
    }

    pub fn driver(&self, agent: &AgentId) -> Option<&dyn AgentAccountDriver> {
        self.agents.builtin(agent).and_then(|a| a.accounts())
    }

    pub fn supports_accounts(&self, agent: &AgentId) -> bool {
        self.driver(agent).is_some()
    }

    pub fn driver_capabilities(&self, agent: &AgentId) -> AccountDriverCapabilities {
        self.driver(agent)
            .map(|d| d.driver_capabilities())
            .unwrap_or_default()
    }

    pub fn effective_isolation(&self, agent: &AgentId, auth_kind: AccountAuthKind) -> AccountIsolation {
        self.driver(agent)
            .map(|d| d.effective_isolation(auth_kind))
            .unwrap_or(match auth_kind {
                AccountAuthKind::ApiKey => AccountIsolation::Isolated,
                AccountAuthKind::Oauth => AccountIsolation::HostActive,
            })
    }

    /// Execute `f` while holding the global host credential lock.
    pub fn with_host_lock<R>(&self, f: impl FnOnce(&HostLockGuard<'_>) -> R) -> R {
        let guard = HostLockGuard {
            mgr: self,
            _guard: self.host_lock.lock().unwrap(),
        };
        f(&guard)
    }

    /// Atomically mutate and persist `ToolAccountsData` for `agent`.
    pub fn mutate_agent_accounts<R>(
        &self,
        agent: &AgentId,
        f: impl FnOnce(&mut ToolAccountsData) -> Result<R>,
    ) -> Result<R> {
        let mut g = self.data.lock().unwrap();
        let td = g.bucket_or_default(agent.as_str());
        let out = f(td)?;
        self.save_file(&g)?;
        Ok(out)
    }

    /// A host environment variable (Windows: also the registry, so values set after the daemon started count).
    pub fn host_env(&self, name: &str) -> Option<String> {
        if let Some(env) = self.test_env.lock().unwrap().as_ref() {
            return env
                .get(name)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty());
        }
        crate::tools::host_env_var(name)
    }

    #[cfg(test)]
    pub fn set_test_env(&self, vars: &[(&str, &str)]) {
        *self.test_env.lock().unwrap() = Some(
            vars.iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        );
    }

    pub fn present_env_overrides(&self, vars: &[&str]) -> Option<String> {
        let present: Vec<&str> = vars
            .iter()
            .copied()
            .filter(|k| self.host_env(k).is_some())
            .collect();
        (!present.is_empty()).then(|| present.join(", "))
    }

    pub fn new_account_id() -> String {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let pid = std::process::id();
        static CTR: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let n = CTR.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        format!("acc_{:x}_{:x}_{}", (nanos as u64) & 0xffffffff, pid, n)
    }

    pub fn base_dir(&self) -> &Path {
        &self.base_dir
    }

    pub fn home_dir(&self) -> &Path {
        &self.home_dir
    }

    pub fn account_dir(&self, agent: &AgentId, account_id: &str) -> PathBuf {
        self.base_dir
            .join("accounts")
            .join(agent.as_str())
            .join(account_id)
    }

    pub fn profile_home(&self, agent: &AgentId, account_id: &str) -> PathBuf {
        self.account_dir(agent, account_id).join("home")
    }

    fn snapshot_path(&self, agent: &AgentId, account_id: &str) -> PathBuf {
        self.account_dir(agent, account_id).join("snapshot.json")
    }

    fn save_file(&self, file: &AccountsFile) -> Result<()> {
        std::fs::create_dir_all(&self.base_dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ =
                std::fs::set_permissions(&self.base_dir, std::fs::Permissions::from_mode(0o700));
        }
        let path = self.base_dir.join("accounts.json");
        let bytes = serde_json::to_string_pretty(file)?;
        atomic_write_restricted(&path, bytes.as_bytes())?;
        Ok(())
    }

    pub fn save_snapshot(
        &self,
        agent: &AgentId,
        account_id: &str,
        snap: &SnapshotBundle,
    ) -> Result<()> {
        let dir = self.account_dir(agent, account_id);
        std::fs::create_dir_all(&dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        }
        let path = self.snapshot_path(agent, account_id);
        let bytes = serde_json::to_string_pretty(snap)?;
        atomic_write_restricted(&path, bytes.as_bytes())?;
        Ok(())
    }

    pub fn load_snapshot(&self, agent: &AgentId, account_id: &str) -> Option<SnapshotBundle> {
        let path = self.snapshot_path(agent, account_id);
        std::fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
    }

    /// Refresh stored identity from a live probe (for example an account/quota RPC).
    ///
    /// For OAuth accounts, live non-empty `email`/`plan` values overwrite stale stored values
    /// (preventing encrypted-credential re-logins from getting stuck on an old account), keep
    /// `account_key` aligned when absent, derived from the previous email, or when the email
    /// switched to another user, clear stale `plan` when the email switched without reporting a
    /// new plan, and rename `label` only when it was a placeholder or auto-derived from the
    /// previous email. For non-OAuth accounts, only missing fields are filled.
    ///
    /// Returns `true` when persisted account metadata changed.
    pub fn refresh_probed_identity(
        &self,
        agent: &AgentId,
        account_id: &str,
        email: Option<&str>,
        plan: Option<&str>,
    ) -> bool {
        let email = email.map(str::trim).filter(|s| !s.is_empty());
        let plan = plan.map(str::trim).filter(|s| !s.is_empty());
        if email.is_none() && plan.is_none() {
            return false;
        }
        let mut g = self.data.lock().unwrap();
        let Some(td) = g.bucket_mut(agent.as_str()) else {
            return false;
        };
        let others: Vec<String> = td
            .accounts
            .iter()
            .filter(|a| a.id != account_id)
            .map(|a| a.label.clone())
            .collect();
        let Some(acc) = td.accounts.iter_mut().find(|a| a.id == account_id) else {
            return false;
        };
        let mut changed = false;
        if acc.auth_kind == AccountAuthKind::Oauth {
            let prev_email = acc.identity.email.clone();
            let email_switched = email
                .zip(prev_email.as_deref())
                .is_some_and(|(new_e, old_e)| !new_e.eq_ignore_ascii_case(old_e));
            if let Some(e) = email {
                if acc.identity.email.as_deref() != Some(e) {
                    acc.identity.email = Some(e.to_string());
                    changed = true;
                }
                let should_update_key = email_switched
                    || acc.identity.account_key.is_none()
                    || prev_email.as_deref().is_some_and(|old_e| {
                        acc.identity
                            .account_key
                            .as_deref()
                            .is_some_and(|k| k.eq_ignore_ascii_case(old_e))
                    });
                if should_update_key && acc.identity.account_key.as_deref() != Some(e) {
                    acc.identity.account_key = Some(e.to_string());
                    changed = true;
                }
                let label_is_auto = is_placeholder_oauth_label(
                    &acc.label,
                    agent.as_str(),
                    acc.identity.workspace.as_deref(),
                ) || prev_email
                    .as_deref()
                    .is_some_and(|old_e| is_auto_email_label(&acc.label, old_e));
                if label_is_auto && !is_auto_email_label(&acc.label, e) {
                    let names: Vec<&str> = others.iter().map(String::as_str).collect();
                    let next_label = unique_label(e.to_string(), &names);
                    if acc.label != next_label {
                        acc.label = next_label;
                        changed = true;
                    }
                }
            }
            if let Some(p) = plan {
                if acc.identity.plan.as_deref() != Some(p) {
                    acc.identity.plan = Some(p.to_string());
                    changed = true;
                }
            } else if email_switched && acc.identity.plan.is_some() {
                acc.identity.plan = None;
                changed = true;
            }
        } else {
            if acc.identity.email.is_none() {
                if let Some(e) = email {
                    acc.identity.email = Some(e.to_string());
                    if acc.identity.account_key.is_none() {
                        acc.identity.account_key = Some(e.to_string());
                    }
                    changed = true;
                }
            }
            if acc.identity.plan.is_none() {
                if let Some(p) = plan {
                    acc.identity.plan = Some(p.to_string());
                    changed = true;
                }
            }
        }
        if changed {
            let _ = self.save_file(&g);
        }
        changed
    }

    pub fn update_identity_if_missing(
        &self,
        agent: &AgentId,
        account_id: &str,
        email: Option<&str>,
        plan: Option<&str>,
    ) {
        let email = email.map(str::trim).filter(|s| !s.is_empty());
        let plan = plan.map(str::trim).filter(|s| !s.is_empty());
        if email.is_none() && plan.is_none() {
            return;
        }
        let mut g = self.data.lock().unwrap();
        let Some(td) = g.bucket_mut(agent.as_str()) else {
            return;
        };
        let others: Vec<String> = td
            .accounts
            .iter()
            .filter(|a| a.id != account_id)
            .map(|a| a.label.clone())
            .collect();
        let Some(acc) = td.accounts.iter_mut().find(|a| a.id == account_id) else {
            return;
        };
        let mut changed = false;
        if acc.identity.email.is_none() {
            if let Some(e) = email {
                acc.identity.email = Some(e.to_string());
                if acc.identity.account_key.is_none() {
                    acc.identity.account_key = Some(e.to_string());
                }
                if acc.auth_kind == AccountAuthKind::Oauth
                    && is_placeholder_oauth_label(
                        &acc.label,
                        agent.as_str(),
                        acc.identity.workspace.as_deref(),
                    )
                {
                    let names: Vec<&str> = others.iter().map(String::as_str).collect();
                    acc.label = unique_label(e.to_string(), &names);
                }
                changed = true;
            }
        }
        if acc.identity.plan.is_none() {
            if let Some(p) = plan {
                acc.identity.plan = Some(p.to_string());
                changed = true;
            }
        }
        if changed {
            let _ = self.save_file(&g);
        }
    }

    pub fn summary(&self, agent: &AgentId) -> (usize, Option<String>, Option<String>) {
        if !self.supports_accounts(agent) {
            return (0, None, None);
        }
        let g = self.data.lock().unwrap();
        let Some(td) = g.bucket(agent.as_str()) else {
            return (0, None, None);
        };
        let count = td.accounts.len();
        let active = td
            .active_account_id
            .as_deref()
            .and_then(|id| td.accounts.iter().find(|a| a.id == id))
            .or_else(|| td.accounts.first());
        (
            count,
            active.map(|a| a.id.clone()),
            active.map(|a| a.label.clone()),
        )
    }

    #[allow(dead_code)]
    pub fn agent_auto_failover(&self, agent: &AgentId) -> bool {
        let g = self.data.lock().unwrap();
        g.bucket(agent.as_str())
            .map(|t| t.auto_failover)
            .unwrap_or(true)
    }

    pub fn active_account_id(&self, agent: &AgentId) -> Option<String> {
        let g = self.data.lock().unwrap();
        g.bucket(agent.as_str())
            .and_then(|t| t.active_account_id.clone())
    }

    pub fn get_stored(&self, agent: &AgentId, account_id: &str) -> Option<StoredAccount> {
        let g = self.data.lock().unwrap();
        g.bucket(agent.as_str())
            .and_then(|t| t.accounts.iter().find(|a| a.id == account_id).cloned())
    }

    pub fn reveal_api_config(&self, agent: &AgentId, account_id: &str) -> Result<ApiKeyConfig> {
        let acc = self
            .get_stored(agent, account_id)
            .ok_or_else(|| err_account_not_found(account_id))?;
        Ok(acc.api_config.unwrap_or_default())
    }

    pub fn all_accounts_for_agent(&self, agent: &AgentId) -> Vec<StoredAccount> {
        let g = self.data.lock().unwrap();
        g.bucket(agent.as_str())
            .map(|t| t.accounts.clone())
            .unwrap_or_default()
    }

    pub fn set_runtime_state(
        &self,
        agent: &AgentId,
        account_id: &str,
        state: AccountState,
        detail: Option<String>,
    ) {
        self.set_runtime_state_i18n(agent, account_id, state, detail, None);
    }

    pub fn set_runtime_state_i18n(
        &self,
        agent: &AgentId,
        account_id: &str,
        state: AccountState,
        detail: Option<String>,
        detail_i18n: Option<ErrorDetail>,
    ) {
        self.runtime
            .lock()
            .unwrap()
            .insert((agent.clone(), account_id.to_string()), (state, detail, detail_i18n));
    }

    pub fn clear_limited_state(&self, agent: &AgentId, account_id: &str) -> bool {
        let mut g = self.runtime.lock().unwrap();
        let key = (agent.clone(), account_id.to_string());
        if matches!(g.get(&key), Some((AccountState::Limited, _, _))) {
            g.insert(key, (AccountState::Ready, None, None));
            true
        } else {
            false
        }
    }

    fn runtime_state(
        &self,
        agent: &AgentId,
        account_id: &str,
    ) -> (AccountState, Option<String>, Option<ErrorDetail>) {
        self.runtime
            .lock()
            .unwrap()
            .get(&(agent.clone(), account_id.to_string()))
            .cloned()
            .unwrap_or((AccountState::Ready, None, None))
    }

    pub fn build_view(
        &self,
        acc: &StoredAccount,
        active_id: Option<&str>,
        in_use_sessions: usize,
        quota: Option<serde_json::Value>,
    ) -> AccountProfileView {
        let (state, state_detail, state_i18n) = self.runtime_state(&acc.agent, &acc.id);
        let mut view = AccountProfileView {
            id: acc.id.clone(),
            agent: Some(acc.agent.clone()),
            tool: acc.agent.legacy_tool_fallback(),
            label: acc.label.clone(),
            auth_kind: acc.auth_kind,
            isolation: self.effective_isolation(&acc.agent, acc.auth_kind),
            active: active_id == Some(acc.id.as_str()),
            in_use_sessions,
            allow_auto_failover: acc.allow_auto_failover,
            priority: acc.priority,
            identity: acc.identity.clone(),
            api_config: acc.api_config.as_ref().map(redact_api_config),
            state,
            state_detail,
            state_i18n,
            quota,
            updated_at: acc.updated_at,
            actual: None,
        };
        if let Some(driver) = self.driver(&acc.agent) {
            driver.enrich_view(self, acc, &mut view);
        }
        view
    }

    /// OAuth accounts saved without an email: read it from the saved snapshot, which also renames
    /// a placeholder label. Tried once per account per manager instance.
    fn backfill_identity_from_snapshots(&self, agent: &AgentId, driver: &dyn AgentAccountDriver) {
        let ids: Vec<String> = {
            let g = self.data.lock().unwrap();
            let Some(td) = g.bucket(agent.as_str()) else {
                return;
            };
            td.accounts
                .iter()
                .filter(|a| a.auth_kind == AccountAuthKind::Oauth && a.identity.email.is_none())
                .map(|a| a.id.clone())
                .collect()
        };
        for id in ids {
            if !self
                .tried_backfill
                .lock()
                .unwrap()
                .insert((agent.clone(), id.clone()))
            {
                continue;
            }
            let Some(snap) = self.load_snapshot(agent, &id) else {
                continue;
            };
            let ident = driver.parse_host_identity(self, &snap);
            self.update_identity_if_missing(
                agent,
                &id,
                ident.email.as_deref(),
                ident.plan.as_deref(),
            );
        }
    }

    pub fn list(
        &self,
        agent_filter: Option<&AgentId>,
        in_use: &HashMap<(AgentId, String), usize>,
        quota_fn: &dyn Fn(&AgentId, &str) -> Option<serde_json::Value>,
        check_native: bool,
    ) -> Vec<ToolAccountsSummary> {
        let target_agents: Vec<(AgentId, &dyn AgentAccountDriver)> = match agent_filter {
            Some(id) => self
                .driver(id)
                .map(|d| vec![(id.clone(), d)])
                .unwrap_or_default(),
            None => self
                .agents
                .builtins()
                .iter()
                .filter_map(|a| a.accounts().map(|d| (a.id().clone(), d)))
                .collect(),
        };
        for (id, driver) in &target_agents {
            self.backfill_identity_from_snapshots(id, *driver);
        }

        let snapshot: Vec<(AgentId, &dyn AgentAccountDriver, ToolAccountsData)> = {
            let g = self.data.lock().unwrap();
            target_agents
                .into_iter()
                .map(|(id, driver)| {
                    let td = g.bucket(id.as_str()).cloned().unwrap_or_default();
                    (id, driver, td)
                })
                .collect()
        };

        snapshot
            .into_iter()
            .map(|(agent_id, driver, td)| {
                let cap = driver.driver_capabilities();
                let active_id = td.active_account_id.clone();
                let accounts: Vec<AccountProfileView> = td
                    .accounts
                    .iter()
                    .map(|a| {
                        let cnt = *in_use.get(&(agent_id.clone(), a.id.clone())).unwrap_or(&0);
                        let q = quota_fn(&agent_id, &a.id);
                        self.build_view(a, active_id.as_deref(), cnt, q)
                    })
                    .collect();
                let native_status = if check_native {
                    Some(driver.probe_native_status(
                        self,
                        &agent_id,
                        &td.accounts,
                        active_id.as_deref(),
                    ))
                } else {
                    None
                };
                ToolAccountsSummary {
                    agent: Some(agent_id.clone()),
                    tool: agent_id.legacy_tool_fallback(),
                    oauth_isolation: cap.oauth_isolation,
                    supports_oauth: cap.supports_oauth,
                    supports_api_key: cap.supports_api_key,
                    supports_device_auth: cap.supports_device_auth,
                    supports_interactive_login: cap.supports_interactive_login,
                    auto_failover: td.auto_failover,
                    active_account_id: active_id,
                    native_status,
                    accounts,
                    auth_schema: Some(driver.auth_schema()),
                }
            })
            .collect()
    }

    /// Resolve launch env, config dir, auth method and fingerprint for `requested_account_id`
    /// (falling back to the agent's `active_account_id` when `None`).
    pub fn resolve(
        &self,
        agent: &AgentId,
        requested_account_id: Option<&str>,
    ) -> Option<ResolvedAccount> {
        let driver = self.driver(agent)?;
        let acc = {
            let g = self.data.lock().unwrap();
            let td = g.bucket(agent.as_str())?;
            if let Some(req) = requested_account_id {
                td.accounts.iter().find(|a| a.id == req)?.clone()
            } else {
                let active = td.active_account_id.as_deref()?;
                td.accounts.iter().find(|a| a.id == active)?.clone()
            }
        };
        Some(self.build_resolved(&acc, driver))
    }

    /// The id `resolve` would pick, without building the launch environment (which may write profile files).
    pub fn resolve_id(&self, agent: &AgentId, requested_account_id: Option<&str>) -> Option<String> {
        if !self.supports_accounts(agent) {
            return None;
        }
        let g = self.data.lock().unwrap();
        let td = g.bucket(agent.as_str())?;
        let id = requested_account_id.or(td.active_account_id.as_deref())?;
        td.accounts.iter().find(|a| a.id == id).map(|a| a.id.clone())
    }

    pub fn resolve_exact(&self, agent: &AgentId, account_id: &str) -> Option<ResolvedAccount> {
        let driver = self.driver(agent)?;
        self.get_stored(agent, account_id)
            .map(|a| self.build_resolved(&a, driver))
    }

    fn build_resolved(&self, acc: &StoredAccount, driver: &dyn AgentAccountDriver) -> ResolvedAccount {
        let isolation = driver.effective_isolation(acc.auth_kind);
        let mut launch = driver.resolve_launch(self, acc);
        launch.env_unset.retain(|k| !launch.env.contains_key(k));

        let mut hasher = Sha256::new();
        hasher.update(acc.id.as_bytes());
        hasher.update(b":");
        hasher.update(if acc.auth_kind == AccountAuthKind::ApiKey {
            b"api".as_slice()
        } else {
            b"oauth".as_slice()
        });
        for (k, v) in &launch.env {
            hasher.update(k.as_bytes());
            hasher.update(b"=");
            hasher.update(v.as_bytes());
            hasher.update(b"\n");
        }
        for u in &launch.env_unset {
            hasher.update(b"!");
            hasher.update(u.as_bytes());
        }
        if let Some(m) = &launch.auth_method {
            hasher.update(m.as_bytes());
        }
        if let Some(extra) = &launch.extra_fingerprint {
            hasher.update(extra.as_bytes());
        }
        let fingerprint = format!("{:x}", hasher.finalize())[..16].to_string();

        ResolvedAccount {
            id: acc.id.clone(),
            label: acc.label.clone(),
            auth_kind: acc.auth_kind,
            isolation,
            identity: acc.identity.clone(),
            env: launch.env,
            env_unset: launch.env_unset,
            data_dir: launch.data_dir,
            auth_method: launch.auth_method,
            fingerprint,
        }
    }

    /// Capture the host agent's current native CLI login as a new AccountProfile.
    #[cfg(test)]
    pub fn capture(&self, agent: &AgentId, label: Option<&str>) -> Result<AccountProfileView> {
        self.capture_with_source(agent, label, None)
    }

    pub fn capture_with_source(
        &self,
        agent: &AgentId,
        label: Option<&str>,
        source: Option<&str>,
    ) -> Result<AccountProfileView> {
        let Some(driver) = self.driver(agent) else {
            bail!(err_tool_unsupported());
        };
        let id = Self::new_account_id();
        let (stored, active_id) = self.with_host_lock(|host| -> Result<(StoredAccount, Option<String>)> {
            let captured = driver.capture_host(self, host, agent, &id, source)?;
            if let Some(snap) = &captured.snapshot {
                validate_host_snapshot_entries(driver, &self.home_dir, snap)?;
                self.save_snapshot(agent, &id, snap)?;
            }
            let now = crate::util::now_ms();
            let mut g = self.data.lock().unwrap();
            let resolved_label = pick_label(
                label,
                &captured.identity,
                agent,
                captured.auth_kind,
                &g,
                driver,
            );
            let stored = StoredAccount {
                id: id.clone(),
                agent: agent.clone(),
                label: resolved_label,
                auth_kind: captured.auth_kind,
                allow_auto_failover: captured.auth_kind == AccountAuthKind::Oauth,
                priority: 0,
                identity: captured.identity,
                api_config: captured.api_config,
                updated_at: now,
            };
            let active_id = {
                let td = g.bucket_or_default(agent.as_str());
                if captured.set_active || td.active_account_id.is_none() {
                    td.active_account_id = Some(id.clone());
                }
                td.accounts.push(stored.clone());
                td.active_account_id.clone()
            };
            self.save_file(&g)?;
            Ok((stored, active_id))
        })?;
        Ok(self.build_view(&stored, active_id.as_deref(), 0, None))
    }

    /// Default `HostActive` capture implementation used by drivers whose host credentials live in
    /// files, keyring, or SQLite rows.
    pub fn capture_host_default<D: AgentAccountDriver + ?Sized>(
        &self,
        host: &HostLockGuard<'_>,
        agent: &AgentId,
        driver: &D,
    ) -> Result<CapturedAccount> {
        let snap = host.take_snapshot(driver)?;
        if snap.is_empty() {
            bail!(AppError::unauthorized(
                "account.noSavedOauthCredentials",
                format!(
                    "No saved OAuth login credentials found for {} on this host",
                    agent.as_str()
                ),
            )
            .param("tool", agent.as_str())
            .param("agent", agent.as_str()));
        }
        driver.on_snapshot_captured(self, &snap, None);
        let identity = driver.parse_host_identity(self, &snap);
        Ok(CapturedAccount {
            auth_kind: AccountAuthKind::Oauth,
            identity,
            api_config: None,
            snapshot: Some(snap),
            set_active: true,
        })
    }

    /// Save or update an account created by in-app OAuth / device-auth login flow.
    pub fn save_oauth_from_dir(
        &self,
        agent: &AgentId,
        target_account_id: Option<&str>,
        label: Option<&str>,
        profile_dir: Option<&Path>,
        host_snapshot: Option<SnapshotBundle>,
        activate_after: bool,
    ) -> Result<AccountProfileView> {
        let Some(driver) = self.driver(agent) else {
            bail!(err_tool_unsupported());
        };
        let validated_target = match target_account_id {
            Some(tid) => Some(validate_account_id(tid)?.to_string()),
            None => None,
        };
        let mut ident = AccountIdentity::default();
        if let Some(dir) = profile_dir {
            ident = driver.parse_profile_dir_identity(dir);
        }
        if let Some(snap) = &host_snapshot {
            validate_host_snapshot_entries(driver, &self.home_dir, snap)?;
            ident = driver.parse_host_identity(self, snap);
        }

        let id = validated_target
            .clone()
            .unwrap_or_else(Self::new_account_id);
        if let Some(snap) = host_snapshot {
            self.save_snapshot(agent, &id, &snap)?;
        }

        let now = crate::util::now_ms();
        let (stored, active_id) = {
            let mut g = self.data.lock().unwrap();
            let fallback_lbl = pick_label(label, &ident, agent, AccountAuthKind::Oauth, &g, driver);
            let td = g.bucket_or_default(agent.as_str());
            let stored = if let Some(tid) = validated_target.as_deref() {
                if let Some(existing) = td.accounts.iter_mut().find(|a| a.id == tid) {
                    if let Some(l) = label.map(str::trim).filter(|s| !s.is_empty()) {
                        existing.label = l.to_string();
                    } else if existing.label.is_empty() || existing.label.starts_with("Pending ") {
                        existing.label = ident
                            .email
                            .clone()
                            .unwrap_or_else(|| format!("{} {}", agent.as_str(), tid));
                    }
                    let was_oauth = existing.auth_kind == AccountAuthKind::Oauth;
                    existing.auth_kind = AccountAuthKind::Oauth;
                    let ident_has_any = ident.email.is_some()
                        || ident.account_key.is_some()
                        || ident.plan.is_some()
                        || ident.workspace.is_some();
                    if ident_has_any || !was_oauth {
                        existing.identity = ident.clone();
                    }
                    existing.api_config = None;
                    existing.updated_at = now;
                    existing.clone()
                } else {
                    let acc = StoredAccount {
                        id: tid.to_string(),
                        agent: agent.clone(),
                        label: fallback_lbl,
                        auth_kind: AccountAuthKind::Oauth,
                        allow_auto_failover: true,
                        priority: 0,
                        identity: ident.clone(),
                        api_config: None,
                        updated_at: now,
                    };
                    td.accounts.push(acc.clone());
                    acc
                }
            } else {
                let acc = StoredAccount {
                    id: id.clone(),
                    agent: agent.clone(),
                    label: fallback_lbl,
                    auth_kind: AccountAuthKind::Oauth,
                    allow_auto_failover: true,
                    priority: 0,
                    identity: ident.clone(),
                    api_config: None,
                    updated_at: now,
                };
                td.accounts.push(acc.clone());
                acc
            };
            if activate_after || td.active_account_id.is_none() {
                td.active_account_id = Some(id.clone());
            }
            let active_id = td.active_account_id.clone();
            let _ = td;
            self.save_file(&g)?;
            (stored, active_id)
        };
        self.set_runtime_state(agent, &id, AccountState::Ready, None);
        crate::probe::clear_account_cache(agent, &id);
        Ok(self.build_view(&stored, active_id.as_deref(), 0, None))
    }

    /// Create or update an API Key profile (or update metadata/failover policy on an existing account).
    pub fn save(&self, req: SaveAccountRequest) -> Result<AccountProfileView> {
        let Some(driver) = self.driver(&req.agent) else {
            bail!(err_tool_unsupported());
        };
        let now = crate::util::now_ms();
        let mut g = self.data.lock().unwrap();
        let td = g.bucket_or_default(req.agent.as_str());

        let id = if let Some(existing_id) = req.id.clone().filter(|s| !s.trim().is_empty()) {
            let existing = td
                .accounts
                .iter_mut()
                .find(|a| a.id == existing_id)
                .ok_or_else(|| err_account_not_found(&existing_id))?;
            if let Some(lbl) = req.label.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                existing.label = lbl.to_string();
            }
            if let Some(allow) = req.allow_auto_failover {
                existing.allow_auto_failover = allow;
            }
            if let Some(prio) = req.priority {
                existing.priority = prio;
            }
            if let Some(incoming_cfg) = req.api_config {
                let merged = merge_api_config(&incoming_cfg, existing.api_config.as_ref())?;
                existing.api_config = Some(merged);
                if existing.auth_kind == AccountAuthKind::ApiKey {
                    existing.identity.provider_or_url_update(&existing.api_config);
                }
            }
            if let Some(vi) = &req.verified_identity {
                if vi.email.is_some() {
                    existing.identity.email = vi.email.clone();
                }
                if vi.account_key.is_some() {
                    existing.identity.account_key = vi.account_key.clone();
                }
                if vi.plan.is_some() {
                    existing.identity.plan = vi.plan.clone();
                }
            }
            existing.updated_at = now;
            let profile_home = self.profile_home(&req.agent, &existing_id);
            let _ = driver.on_profile_saved(self, existing, &profile_home, false);
            existing_id
        } else {
            let auth_kind = req.auth_kind.unwrap_or(AccountAuthKind::ApiKey);
            if auth_kind != AccountAuthKind::ApiKey {
                bail!(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "account.oauthAddRequiresLoginOrCapture",
                    "To add an OAuth account, capture the current login or use in-app login",
                ));
            }
            let api_cfg = req.api_config.ok_or_else(|| {
                AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "account.missingApiConfig",
                    "Missing API key configuration",
                )
            })?;
            let merged = merge_api_config(&api_cfg, None)?;
            if merged.api_key.is_empty()
                && merged.auth_token.is_empty()
                && merged.extra_env.is_empty()
            {
                bail!(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "account.missingApiKeyOrToken",
                    "Please enter an API Key or Auth Token",
                ));
            }
            let new_id = Self::new_account_id();
            let mut ident = req.verified_identity.unwrap_or_default();
            if ident.plan.is_none() && !merged.provider_name.is_empty() {
                ident.plan = Some(merged.provider_name.clone());
            }
            if ident.workspace.is_none() && !merged.base_url.is_empty() {
                ident.workspace = Some(merged.base_url.clone());
            }
            let existing_labels: Vec<String> = td.accounts.iter().map(|a| a.label.clone()).collect();
            let lbl = pick_api_key_label(
                req.label.as_deref(),
                &ident,
                &req.agent,
                &merged,
                &existing_labels,
                driver,
            );
            let new_acc = StoredAccount {
                id: new_id.clone(),
                agent: req.agent.clone(),
                label: lbl,
                auth_kind: AccountAuthKind::ApiKey,
                allow_auto_failover: req.allow_auto_failover.unwrap_or(false),
                priority: req.priority.unwrap_or(0),
                identity: ident,
                api_config: Some(merged),
                updated_at: now,
            };
            let profile_home = self.profile_home(&req.agent, &new_id);
            driver.on_profile_saved(self, &new_acc, &profile_home, false)?;
            td.accounts.push(new_acc);
            new_id
        };

        if req.activate || td.active_account_id.is_none() {
            td.active_account_id = Some(id.clone());
        }
        let stored = td.accounts.iter().find(|a| a.id == id).unwrap().clone();
        let active_id = td.active_account_id.clone();
        let _ = td;
        self.save_file(&g)?;
        drop(g);
        Ok(self.build_view(&stored, active_id.as_deref(), 0, None))
    }

    pub fn delete(&self, agent: &AgentId, account_id: &str) -> Result<()> {
        let account_id = validate_account_id(account_id)?;
        {
            let mut g = self.data.lock().unwrap();
            let Some(td) = g.bucket_mut(agent.as_str()) else {
                bail!(err_account_not_found(account_id));
            };
            let before = td.accounts.len();
            td.accounts.retain(|a| a.id != account_id);
            if td.accounts.len() == before {
                bail!(err_account_not_found(account_id));
            }
            if td.active_account_id.as_deref() == Some(account_id) {
                td.active_account_id = td.accounts.first().map(|a| a.id.clone());
            }
            self.save_file(&g)?;
        }
        self.runtime
            .lock()
            .unwrap()
            .remove(&(agent.clone(), account_id.to_string()));
        let prof_home = self.profile_home(agent, account_id);
        if let Some(driver) = self.driver(agent) {
            driver.on_profile_deleted(&prof_home);
        }
        for sub in ["skills", "commands"] {
            unlink_dir_link(&prof_home.join(sub));
        }
        let dir = self.account_dir(agent, account_id);
        let safe_to_rm = !["skills", "commands"].iter().any(|sub| {
            std::fs::symlink_metadata(prof_home.join(sub)).is_ok_and(|m| is_dir_link(&m))
        });
        if dir.exists() && safe_to_rm {
            let _ = std::fs::remove_dir_all(&dir);
        }
        Ok(())
    }

    /// Put the accounts in `ids` order (unknown ids ignored, missing ones keep their place after them) and reset
    /// priorities, so automatic failover follows the list order.
    pub fn reorder(&self, agent: &AgentId, ids: &[String]) -> Result<()> {
        let mut g = self.data.lock().unwrap();
        let td = g.bucket_mut(agent.as_str()).ok_or_else(|| {
            AppError::coded(
                error_codes::NOT_FOUND,
                "account.noAccountsForTool",
                format!("No accounts found for {}", agent.as_str()),
            )
            .param("tool", agent.as_str())
            .param("agent", agent.as_str())
        })?;
        let rank = |id: &str| ids.iter().position(|x| x == id).unwrap_or(usize::MAX);
        td.accounts.sort_by_key(|a| rank(&a.id));
        for a in td.accounts.iter_mut() {
            a.priority = 0;
        }
        self.save_file(&g)?;
        Ok(())
    }

    pub fn set_policy(&self, agent: &AgentId, auto_failover: bool) -> Result<()> {
        if !self.supports_accounts(agent) {
            bail!(err_tool_unsupported());
        }
        let mut g = self.data.lock().unwrap();
        let td = g.bucket_or_default(agent.as_str());
        td.auto_failover = auto_failover;
        self.save_file(&g)?;
        Ok(())
    }

    pub fn activate(&self, agent: &AgentId, account_id: &str) -> Result<ActivateOutcome> {
        let account_id = validate_account_id(account_id)?;
        let Some(driver) = self.driver(agent) else {
            bail!(err_tool_unsupported());
        };
        let (stored, host_switched) = self.with_host_lock(|host| -> Result<(StoredAccount, bool)> {
            let (target, prev_active_id) = {
                let g = self.data.lock().unwrap();
                let td = g
                    .bucket(agent.as_str())
                    .ok_or_else(|| err_account_not_found(account_id))?;
                let acc = td
                    .accounts
                    .iter()
                    .find(|a| a.id == account_id)
                    .cloned()
                    .ok_or_else(|| err_account_not_found(account_id))?;
                (acc, td.active_account_id.clone())
            };

            let isolation = driver.effective_isolation(target.auth_kind);
            let mut backup_for_rollback: Option<SnapshotBundle> = None;
            let host_switched = if isolation == AccountIsolation::HostActive {
                let target_snap = self.load_snapshot(agent, account_id).ok_or_else(|| {
                    AppError::coded(
                        error_codes::NOT_FOUND,
                        "account.missingHostSnapshot",
                        format!(
                            "Account {} is missing its host credential snapshot; please re-login or re-capture",
                            target.label
                        ),
                    )
                    .param("label", target.label.as_str())
                })?;
                validate_host_snapshot_entries(driver, &self.home_dir, &target_snap)?;
                driver.validate_host_snapshot_for_activate(&target_snap)?;
                let backup = host.take_snapshot(driver)?;

                // Save refreshed tokens from current host active account back into its snapshot before swapping out.
                if let Some(prev_id) = prev_active_id.as_deref() {
                    if prev_id != account_id && !backup.is_empty() {
                        if let Some(prev_acc) = self.get_stored(agent, prev_id) {
                            if driver.effective_isolation(prev_acc.auth_kind)
                                == AccountIsolation::HostActive
                                && driver.is_host_snapshot_saveable(&backup)
                            {
                                let cur_ident = driver.parse_host_identity(self, &backup);
                                if cur_ident.matches_or_unknown(&prev_acc.identity) {
                                    let _ = self.save_snapshot(agent, prev_id, &backup);
                                }
                            }
                        }
                    }
                }

                if let Err(err) = host.restore_snapshot(agent, driver, &target_snap) {
                    let _ = host.restore_snapshot(agent, driver, &backup);
                    return Err(AppError::i18n(
                        "account.switchRollback",
                        format!("Failed to switch host credentials (rolled back): {err}"),
                    )
                    .param_cause("cause", err_detail(&err), err.to_string())
                    .into());
                }
                backup_for_rollback = Some(backup);
                true
            } else {
                false
            };

            let mut g = self.data.lock().unwrap();
            let found = g
                .bucket_mut(agent.as_str())
                .and_then(|td| td.accounts.iter().find(|a| a.id == account_id).cloned());
            let Some(stored) = found else {
                drop(g);
                if let Some(ref backup) = backup_for_rollback {
                    let _ = host.restore_snapshot(agent, driver, backup);
                }
                bail!(err_account_not_found(account_id));
            };
            {
                let td = g.bucket_or_default(agent.as_str());
                td.active_account_id = Some(account_id.to_string());
            }
            if let Err(err) = self.save_file(&g) {
                if let Some(td) = g.bucket_mut(agent.as_str()) {
                    td.active_account_id = prev_active_id;
                }
                drop(g);
                if let Some(ref backup) = backup_for_rollback {
                    let _ = host.restore_snapshot(agent, driver, backup);
                }
                return Err(err);
            }
            Ok((stored, host_switched))
        })?;
        Ok(ActivateOutcome {
            account: self.build_view(&stored, Some(account_id), 0, None),
            host_switched,
        })
    }

    pub fn next_failover_candidate(
        &self,
        agent: &AgentId,
        current_id: Option<&str>,
        tried_ids: &[String],
    ) -> Option<StoredAccount> {
        let g = self.data.lock().unwrap();
        let td = g.bucket(agent.as_str())?;
        if !td.auto_failover {
            return None;
        }
        let runtime = self.runtime.lock().unwrap();
        let mut candidates: Vec<(usize, &StoredAccount)> = td
            .accounts
            .iter()
            .enumerate()
            .filter(|(_, a)| {
                if current_id == Some(a.id.as_str()) {
                    return false;
                }
                if tried_ids.iter().any(|t| t == &a.id) {
                    return false;
                }
                if !a.allow_auto_failover {
                    return false;
                }
                let st = runtime
                    .get(&(agent.clone(), a.id.clone()))
                    .map(|(s, _, _)| *s)
                    .unwrap_or(AccountState::Ready);
                st == AccountState::Ready
            })
            .collect();
        candidates.sort_by(|(idx_a, a), (idx_b, b)| {
            b.priority.cmp(&a.priority).then_with(|| idx_a.cmp(idx_b))
        });
        candidates.first().map(|(_, a)| (*a).clone())
    }

    /// Copy an explicit source session file into `to_id`'s isolated home so native resume
    /// works even when history originated in host or another managed profile.
    pub fn copy_session_history_from_path(
        &self,
        agent: &AgentId,
        src_file: Option<&Path>,
        to_id: &str,
        external_id: &str,
    ) -> Result<bool> {
        let Some(src) = src_file.filter(|p| p.is_file()) else {
            return self.copy_session_history_for_switch(agent, None, to_id, external_id);
        };
        let Some(driver) = self.driver(agent) else {
            return Ok(false);
        };
        let to_acc = self.get_stored(agent, to_id).ok_or_else(|| {
            AppError::coded(
                error_codes::NOT_FOUND,
                "account.targetNotFound",
                format!("Target account not found: {to_id}"),
            )
            .param("id", to_id)
        })?;
        if driver.effective_isolation(to_acc.auth_kind) != AccountIsolation::Isolated {
            return Ok(false);
        }
        driver.copy_session_history(self, None, Some(src), &to_acc, external_id)
    }

    /// Snapshot/copy session history into `to_id`'s isolated home so native resume preserves
    /// full model context across accounts on the same session.
    pub fn copy_session_history_for_switch(
        &self,
        agent: &AgentId,
        from_id: Option<&str>,
        to_id: &str,
        external_id: &str,
    ) -> Result<bool> {
        let Some(driver) = self.driver(agent) else {
            return Ok(false);
        };
        let to_acc = self.get_stored(agent, to_id).ok_or_else(|| {
            AppError::coded(
                error_codes::NOT_FOUND,
                "account.targetNotFound",
                format!("Target account not found: {to_id}"),
            )
            .param("id", to_id)
        })?;
        if driver.effective_isolation(to_acc.auth_kind) != AccountIsolation::Isolated {
            return Ok(false);
        }
        driver.copy_session_history(self, from_id, None, &to_acc, external_id)
    }

    /// Shared helper for agents whose session history lives under `<config_dir>/projects/<dir>/<id>.jsonl`.
    pub fn copy_projects_jsonl_history(
        &self,
        agent: &AgentId,
        native_config_dir: &Path,
        from_id: Option<&str>,
        src_file: Option<&Path>,
        to_acc: &StoredAccount,
        external_id: &str,
    ) -> Result<bool> {
        let filename = format!("{external_id}.jsonl");
        let resolved_src = match src_file {
            Some(p) => p.to_path_buf(),
            None => {
                let src_dir = match from_id {
                    Some(fid) => self.profile_home(agent, fid),
                    None => native_config_dir.to_path_buf(),
                };
                let Some(found) = find_exact_file_recursive(&src_dir.join("projects"), &filename)
                else {
                    return Ok(false);
                };
                found
            }
        };
        let dst_dir = self.profile_home(agent, &to_acc.id);
        let rel = tail_after_dir(&resolved_src, "projects").unwrap_or_else(|| {
            resolved_src
                .parent()
                .and_then(|p| p.file_name())
                .map(|d| PathBuf::from(d).join(&filename))
                .unwrap_or_else(|| PathBuf::from(&filename))
        });
        let dst_file = dst_dir.join("projects").join(rel);
        if resolved_src == dst_file {
            return Ok(true);
        }
        if let Some(parent) = dst_file.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if !dst_file.exists() {
            if std::fs::hard_link(&resolved_src, &dst_file).is_err() {
                atomic_copy_restricted(&resolved_src, &dst_file)?;
            } else {
                crate::util::restrict_file(&dst_file);
            }
        }
        Ok(true)
    }

    pub fn export_bundle(&self, agent: &AgentId, account_id: &str) -> Result<serde_json::Value> {
        let Some(driver) = self.driver(agent) else {
            bail!(err_tool_unsupported());
        };
        let acc = self
            .get_stored(agent, account_id)
            .ok_or_else(|| err_account_not_found(account_id))?;
        let mut snap = self.load_snapshot(agent, account_id).unwrap_or_default();
        let home = self.profile_home(agent, account_id);
        let files = driver.discover_exportable_profile_files(&home, acc.auth_kind);
        if !files.is_empty() {
            for rel in files {
                if !is_safe_rel(&rel) {
                    continue;
                }
                let p = home.join(&rel);
                if let Ok(bytes) = std::fs::read(&p) {
                    snap.profile_files.insert(
                        rel,
                        base64::engine::general_purpose::STANDARD.encode(bytes),
                    );
                }
            }
        }
        Ok(serde_json::json!({
            "version": 1,
            "agent": acc.agent.as_str(),
            "tool": acc.agent.to_legacy_pair().0,
            "exportedAt": crate::util::now_ms(),
            "account": {
                "label": acc.label,
                "authKind": acc.auth_kind,
                "allowAutoFailover": acc.allow_auto_failover,
                "priority": acc.priority,
                "identity": acc.identity,
                "apiConfig": acc.api_config,
            },
            "snapshot": snap,
        }))
    }

    /// Import an exported credential bundle as a new account profile on this host.
    pub fn import_bundle(&self, bundle: serde_json::Value) -> Result<AccountProfileView> {
        if bundle["version"].as_u64() != Some(1) {
            bail!(AppError::unsupported(
                "account.bundleUnsupportedVersion",
                "Unsupported credential bundle version",
            ));
        }
        let raw_agent = bundle["agent"]
            .as_str()
            .or_else(|| bundle["tool"].as_str())
            .ok_or_else(|| {
                AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "account.bundleInvalidTool",
                    "Credential bundle is missing or has an invalid tool type",
                )
            })?;
        let agent = AgentId::try_new(raw_agent).map_err(|_| {
            AppError::coded(
                error_codes::INVALID_PARAMS,
                "account.bundleInvalidTool",
                "Credential bundle is missing or has an invalid tool type",
            )
        })?;
        let Some(driver) = self.driver(&agent) else {
            bail!(err_tool_unsupported());
        };
        let meta = &bundle["account"];
        let auth_kind: AccountAuthKind = serde_json::from_value(meta["authKind"].clone())?;
        let identity: AccountIdentity =
            serde_json::from_value(meta["identity"].clone()).unwrap_or_default();
        let api_config: Option<ApiKeyConfig> =
            serde_json::from_value(meta["apiConfig"].clone()).unwrap_or(None);
        let allow_auto_failover = meta["allowAutoFailover"]
            .as_bool()
            .unwrap_or(auth_kind == AccountAuthKind::Oauth);
        let priority = meta["priority"].as_i64().unwrap_or(0) as i32;
        let snap: SnapshotBundle =
            serde_json::from_value(bundle["snapshot"].clone()).unwrap_or_default();
        validate_host_snapshot_entries(driver, &self.home_dir, &snap)?;
        for rel in snap.profile_files.keys() {
            if !is_safe_rel(rel) {
                bail!(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "account.bundleInvalidPath",
                    format!("Credential bundle contains an invalid path: {rel}"),
                )
                .param("path", rel.as_str()));
            }
        }

        let new_id = Self::new_account_id();
        let dir = self.account_dir(&agent, &new_id);
        let home = self.profile_home(&agent, &new_id);
        std::fs::create_dir_all(&home)?;

        for (rel, b64) in &snap.profile_files {
            if !is_safe_rel(rel) {
                bail!(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "account.bundleInvalidPath",
                    format!("Credential bundle contains an invalid path: {rel}"),
                )
                .param("path", rel.as_str()));
            }
            let raw = base64::engine::general_purpose::STANDARD
                .decode(b64)
                .map_err(|e| {
                    AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "account.bundleDecodeFailed",
                        format!("Failed to decode credential bundle: {e}"),
                    )
                    .param("cause", e.to_string())
                })?;
            let dst = home.join(rel);
            if let Some(p) = dst.parent() {
                std::fs::create_dir_all(p)?;
            }
            atomic_write_restricted(&dst, &raw)?;
        }
        if !snap.files.is_empty() || !snap.keyring.is_empty() || !snap.db_rows.is_empty() {
            let mut host_only = snap;
            host_only.profile_files.clear();
            self.save_snapshot(&agent, &new_id, &host_only)?;
        }

        let mut g = self.data.lock().unwrap();
        let raw_label = meta["label"].as_str();
        let label = pick_label(raw_label, &identity, &agent, auth_kind, &g, driver);
        let stored = StoredAccount {
            id: new_id.clone(),
            agent: agent.clone(),
            label,
            auth_kind,
            allow_auto_failover,
            priority,
            identity,
            api_config,
            updated_at: crate::util::now_ms(),
        };
        driver.on_profile_saved(self, &stored, &home, true)?;
        let active_id = {
            let td = g.bucket_or_default(agent.as_str());
            td.accounts.push(stored.clone());
            if td.active_account_id.is_none()
                && driver.effective_isolation(auth_kind) == AccountIsolation::Isolated
            {
                td.active_account_id = Some(new_id.clone());
            }
            td.active_account_id.clone()
        };
        if let Err(e) = self.save_file(&g) {
            let _ = std::fs::remove_dir_all(&dir);
            return Err(e);
        }
        drop(g);
        Ok(self.build_view(&stored, active_id.as_deref(), 0, None))
    }

    /// Capture credentials a sign-in left in `staging_home` (with HOME/USERPROFILE/APPDATA pointed there).
    /// Keyring entries are global and snapshotted live only when `driver.login_writes_global_keyring()`.
    pub fn take_snapshot_in_home(
        &self,
        agent: &AgentId,
        staging_home: &Path,
    ) -> Result<SnapshotBundle> {
        let Some(driver) = self.driver(agent) else {
            bail!(err_tool_unsupported());
        };
        let mut files = BTreeMap::new();
        for (rel, abs) in driver.staging_auth_paths(staging_home) {
            if !abs.starts_with(staging_home) || !abs.is_file() {
                continue;
            }
            if let Ok(bytes) = std::fs::read(&abs) {
                files.insert(
                    rel,
                    base64::engine::general_purpose::STANDARD.encode(bytes),
                );
            }
        }
        let keyring = if driver.login_writes_global_keyring() {
            driver
                .keyring_spec()
                .and_then(|s| keyring::snapshot(s).ok())
                .unwrap_or_default()
        } else {
            vec![]
        };
        let db_rows = driver.take_db_rows(staging_home)?;
        Ok(SnapshotBundle {
            files,
            keyring,
            profile_files: BTreeMap::new(),
            db_rows,
        })
    }

    #[allow(dead_code)]
    pub fn take_host_snapshot(&self, agent: &AgentId) -> Result<SnapshotBundle> {
        let Some(driver) = self.driver(agent) else {
            bail!(err_tool_unsupported());
        };
        self.with_host_lock(|host| host.take_snapshot(driver))
    }

    pub fn restore_host_snapshot(&self, agent: &AgentId, snap: &SnapshotBundle) -> Result<()> {
        let Some(driver) = self.driver(agent) else {
            bail!(err_tool_unsupported());
        };
        self.with_host_lock(|host| host.restore_snapshot(agent, driver, snap))
    }

    #[allow(dead_code)]
    pub fn clear_host_live(&self, agent: &AgentId) -> Result<()> {
        let empty = SnapshotBundle::default();
        self.restore_host_snapshot(agent, &empty)
    }

    fn take_host_snapshot_unlocked<D: AgentAccountDriver + ?Sized>(
        &self,
        driver: &D,
    ) -> Result<SnapshotBundle> {
        let mut files = BTreeMap::new();
        for (rel, abs) in driver.host_auth_paths(&self.home_dir) {
            if abs.is_file() {
                if let Ok(bytes) = std::fs::read(&abs) {
                    files.insert(
                        rel,
                        base64::engine::general_purpose::STANDARD.encode(bytes),
                    );
                }
            }
        }
        let keyring = driver
            .keyring_spec()
            .and_then(|s| keyring::snapshot(s).ok())
            .unwrap_or_default();
        let db_rows = driver.take_db_rows(&self.home_dir)?;
        Ok(SnapshotBundle {
            files,
            keyring,
            profile_files: BTreeMap::new(),
            db_rows,
        })
    }

    pub fn host_epoch(&self, agent: &AgentId) -> u64 {
        self.host_epoch
            .lock()
            .unwrap()
            .get(agent)
            .copied()
            .unwrap_or(0)
    }

    pub fn bump_host_epoch(&self, agent: &AgentId) {
        *self
            .host_epoch
            .lock()
            .unwrap()
            .entry(agent.clone())
            .or_insert(0) += 1;
    }

    fn restore_host_snapshot_unlocked<D: AgentAccountDriver + ?Sized>(
        &self,
        agent: &AgentId,
        driver: &D,
        snap: &SnapshotBundle,
    ) -> Result<()> {
        self.bump_host_epoch(agent);
        let r = self.write_host_snapshot_unlocked(driver, snap);
        self.bump_host_epoch(agent);
        r
    }

    fn write_host_snapshot_unlocked<D: AgentAccountDriver + ?Sized>(
        &self,
        driver: &D,
        snap: &SnapshotBundle,
    ) -> Result<()> {
        validate_host_snapshot_entries(driver, &self.home_dir, snap)?;
        // The database first: it's the step that can fail (locked), before any file is touched.
        driver.restore_db_rows(&self.home_dir, &snap.db_rows)?;
        let auth_path_map: HashMap<String, PathBuf> = driver
            .host_auth_paths(&self.home_dir)
            .into_iter()
            .map(|(rel, abs)| (rel.replace('\\', "/"), abs))
            .collect();
        let snap_keys_norm: std::collections::HashSet<String> = snap
            .files
            .keys()
            .map(|k| k.replace('\\', "/"))
            .collect();
        for (rel, abs) in &auth_path_map {
            if !snap_keys_norm.contains(rel) && abs.exists() {
                let _ = std::fs::remove_file(abs);
            }
        }
        for (rel, b64) in &snap.files {
            if !is_safe_rel(rel) {
                bail!(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "account.snapshotInvalidPath",
                    format!("Invalid credential file path: {rel}"),
                )
                .param("path", rel.as_str()));
            }
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(b64)
                .map_err(|e| {
                    AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "account.snapshotDecodeFailed",
                        format!("Failed to decode credential snapshot: {e}"),
                    )
                    .param("cause", e.to_string())
                })?;
            let norm_rel = rel.replace('\\', "/");
            let abs = auth_path_map
                .get(&norm_rel)
                .cloned()
                .unwrap_or_else(|| self.home_dir.join(&norm_rel));
            if let Some(parent) = abs.parent() {
                std::fs::create_dir_all(parent)?;
            }
            atomic_write_restricted(&abs, &bytes)?;
        }
        if let Some(spec) = driver.keyring_spec() {
            keyring::restore(spec, &snap.keyring)?;
        }
        driver.after_host_snapshot_restored(&self.home_dir, snap);
        Ok(())
    }

    pub fn on_snapshot_captured(
        &self,
        agent: &AgentId,
        snap: &SnapshotBundle,
        home: Option<&Path>,
    ) {
        if let Some(driver) = self.driver(agent) {
            driver.on_snapshot_captured(self, snap, home);
        }
    }

    #[cfg(test)]
    pub fn parse_host_identity(&self, agent: &AgentId, snap: &SnapshotBundle) -> AccountIdentity {
        self.driver(agent)
            .map(|d| d.parse_host_identity(self, snap))
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub fn probe_native_status(
        &self,
        agent: &AgentId,
        accounts: &[StoredAccount],
        active_id: Option<&str>,
    ) -> ToolNativeStatus {
        self.driver(agent)
            .map(|d| d.probe_native_status(self, agent, accounts, active_id))
            .unwrap_or_default()
    }

    /// Default native status probe shared by snapshot-based agents.
    pub fn probe_native_status_default<D: AgentAccountDriver + ?Sized>(
        &self,
        _agent: &AgentId,
        driver: &D,
        accounts: &[StoredAccount],
        active_id: Option<&str>,
    ) -> ToolNativeStatus {
        let env_override = self.present_env_overrides(driver.native_env_override_vars());
        let snap = self.take_host_snapshot_unlocked(driver).unwrap_or_default();
        let logged_in = !snap.is_empty();
        if logged_in {
            driver.on_snapshot_captured(self, &snap, None);
        }
        let ident = if logged_in {
            driver.parse_host_identity(self, &snap)
        } else {
            AccountIdentity::default()
        };
        let host_active = driver.oauth_isolation() == AccountIsolation::HostActive;
        let matched = if logged_in {
            find_matching_account(accounts, &ident, AccountAuthKind::Oauth).or_else(|| {
                active_id
                    .filter(|_| host_active)
                    .and_then(|id| accounts.iter().find(|a| a.id == id))
                    .filter(|a| a.auth_kind == AccountAuthKind::Oauth)
                    .map(|a| a.id.clone())
            })
        } else {
            None
        };
        let (detail, detail_i18n) = if env_override.is_some() {
            if let Some((msg, i18n)) = driver.native_env_override_detail() {
                (Some(msg), Some(i18n))
            } else if !logged_in {
                (
                    Some("No system login credentials detected".into()),
                    Some(ErrorDetail::new("account.nativeNoCredentials")),
                )
            } else {
                (None, None)
            }
        } else if !logged_in {
            (
                Some("No system login credentials detected".into()),
                Some(ErrorDetail::new("account.nativeNoCredentials")),
            )
        } else {
            (None, None)
        };
        ToolNativeStatus {
            logged_in,
            actual: None,
            auth_method: logged_in.then(|| "oauth".into()),
            email: ident.email,
            plan: ident.plan,
            env_override,
            matched_account_id: matched,
            env_api_key_matched_id: None,
            has_local_oauth: logged_in,
            detail,
            detail_i18n,
        }
    }
}

trait IdentityExt {
    fn matches_or_unknown(&self, other: &AccountIdentity) -> bool;
    fn provider_or_url_update(&mut self, cfg: &Option<ApiKeyConfig>);
}

impl IdentityExt for AccountIdentity {
    fn matches_or_unknown(&self, other: &AccountIdentity) -> bool {
        if let (Some(a), Some(b)) = (&self.account_key, &other.account_key) {
            return a == b;
        }
        if let (Some(a), Some(b)) = (&self.email, &other.email) {
            return a.eq_ignore_ascii_case(b);
        }
        true
    }

    fn provider_or_url_update(&mut self, cfg: &Option<ApiKeyConfig>) {
        if let Some(c) = cfg {
            self.plan = (!c.provider_name.is_empty()).then(|| c.provider_name.clone());
            self.workspace = (!c.base_url.is_empty()).then(|| c.base_url.clone());
        }
    }
}

pub fn find_matching_api_key(accounts: &[StoredAccount], api_key: &str) -> Option<String> {
    accounts
        .iter()
        .find(|a| {
            a.auth_kind == AccountAuthKind::ApiKey
                && a.api_config.as_ref().is_some_and(|c| c.api_key == api_key)
        })
        .map(|a| a.id.clone())
}

pub fn find_matching_account(
    accounts: &[StoredAccount],
    ident: &AccountIdentity,
    auth_kind: AccountAuthKind,
) -> Option<String> {
    accounts
        .iter()
        .find(|a| {
            a.auth_kind == auth_kind
                && ((ident.account_key.is_some() && a.identity.account_key == ident.account_key)
                    || (ident.email.is_some()
                        && a.identity
                            .email
                            .as_deref()
                            .zip(ident.email.as_deref())
                            .is_some_and(|(x, y)| x.eq_ignore_ascii_case(y))))
        })
        .map(|a| a.id.clone())
}

fn is_auto_email_label(label: &str, email: &str) -> bool {
    if label.eq_ignore_ascii_case(email) {
        return true;
    }
    let Some((head, tail)) = label.rsplit_once(" #") else {
        return false;
    };
    head.eq_ignore_ascii_case(email)
        && !tail.is_empty()
        && tail.bytes().all(|b| b.is_ascii_digit())
}

fn is_placeholder_oauth_label(label: &str, agent_id: &str, workspace: Option<&str>) -> bool {
    let generic = format!("{agent_id} OAuth");
    let is = |base: &str| {
        label == base
            || label
                .strip_prefix(&format!("{base} #"))
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    };
    is(&generic) || workspace.is_some_and(is)
}

pub fn unique_label(base: String, existing: &[&str]) -> String {
    if !existing.contains(&base.as_str()) {
        return base;
    }
    for i in 2..=999 {
        let cand = format!("{base} #{i}");
        if !existing.contains(&cand.as_str()) {
            return cand;
        }
    }
    format!("{base} ({})", crate::util::now_ms())
}

fn pick_api_key_label(
    requested: Option<&str>,
    ident: &AccountIdentity,
    agent: &AgentId,
    cfg: &ApiKeyConfig,
    existing_owned: &[String],
    driver: &dyn AgentAccountDriver,
) -> String {
    if let Some(s) = requested.map(str::trim).filter(|s| !s.is_empty()) {
        return s.to_string();
    }
    let existing: Vec<&str> = existing_owned.iter().map(String::as_str).collect();
    let base = if let Some(email) = &ident.email {
        format!("{email} (API Key)")
    } else if !cfg.provider_name.is_empty() {
        format!("{} ({})", agent.as_str(), cfg.provider_name)
    } else if let Some(default_lbl) = driver.default_api_key_label() {
        default_lbl.to_string()
    } else {
        format!("{} API Key", agent.as_str())
    };
    unique_label(base, &existing)
}

fn pick_label(
    requested: Option<&str>,
    ident: &AccountIdentity,
    agent: &AgentId,
    auth_kind: AccountAuthKind,
    file: &AccountsFile,
    driver: &dyn AgentAccountDriver,
) -> String {
    if let Some(s) = requested.map(str::trim).filter(|s| !s.is_empty()) {
        return s.to_string();
    }
    let existing: Vec<&str> = file
        .bucket(agent.as_str())
        .map(|t| t.accounts.iter().map(|a| a.label.as_str()).collect())
        .unwrap_or_default();
    let base = match (auth_kind, ident.email.as_deref()) {
        (AccountAuthKind::ApiKey, Some(email)) => format!("{email} (API Key)"),
        (_, Some(email)) => email.to_string(),
        (AccountAuthKind::ApiKey, None)
            if driver.prefer_plan_in_api_key_label() && ident.plan.is_some() =>
        {
            format!(
                "{} ({})",
                agent.as_str(),
                ident.plan.as_deref().unwrap_or_default()
            )
        }
        _ => ident.workspace.clone().unwrap_or_else(|| match auth_kind {
            AccountAuthKind::Oauth => format!("{} OAuth", agent.as_str()),
            AccountAuthKind::ApiKey => driver
                .default_api_key_label()
                .map(str::to_string)
                .unwrap_or_else(|| format!("{} API Key", agent.as_str())),
        }),
    };
    unique_label(base, &existing)
}

fn is_sensitive_env_key(k: &str) -> bool {
    let u = k.to_ascii_uppercase();
    [
        "KEY",
        "TOKEN",
        "SECRET",
        "PASS",
        "AUTH",
        "CREDENTIAL",
        "PRIVATE",
        "CERT",
        "COOKIE",
        "BEARER",
        "PEM",
        "PWD",
        "SESSION",
    ]
    .iter()
    .any(|&pat| u.contains(pat))
}

fn redact_api_config(cfg: &ApiKeyConfig) -> ApiKeyConfig {
    ApiKeyConfig {
        api_key: if cfg.api_key.is_empty() {
            String::new()
        } else {
            REDACTED.into()
        },
        auth_token: if cfg.auth_token.is_empty() {
            String::new()
        } else {
            REDACTED.into()
        },
        base_url: cfg.base_url.clone(),
        default_model: cfg.default_model.clone(),
        provider_name: cfg.provider_name.clone(),
        extra_env: cfg
            .extra_env
            .iter()
            .map(|(k, v)| {
                if !v.is_empty() && is_sensitive_env_key(k) {
                    (k.clone(), REDACTED.into())
                } else {
                    (k.clone(), v.clone())
                }
            })
            .collect(),
    }
}

fn merge_api_config(
    incoming: &ApiKeyConfig,
    existing: Option<&ApiKeyConfig>,
) -> Result<ApiKeyConfig> {
    let same_base_url = existing.is_some_and(|e| e.base_url.trim() == incoming.base_url.trim());
    let has_masked = incoming.api_key == REDACTED
        || incoming.auth_token == REDACTED
        || incoming.extra_env.values().any(|v| v == REDACTED);
    let extra_env_mutated = existing.is_none_or(|e| {
        incoming.extra_env.iter().any(|(raw_k, v)| {
            let k = raw_k.trim();
            if k.is_empty() || v == REDACTED {
                return false;
            }
            e.extra_env.get(k).map(String::as_str) != Some(v.as_str())
        })
    });
    if has_masked && (!same_base_url || extra_env_mutated) {
        bail!(AppError::coded(
            error_codes::INVALID_PARAMS,
            "account.missingApiKeyOrToken",
            "Endpoint or environment overrides changed; please re-enter the API Key or Auth Token",
        ));
    }
    let keep = |val: &str, old: Option<&str>| -> String {
        if val == REDACTED {
            old.unwrap_or("").to_string()
        } else {
            val.trim().to_string()
        }
    };
    let mut extra_env = BTreeMap::new();
    for (k, v) in &incoming.extra_env {
        let k = k.trim().to_string();
        if k.is_empty() {
            continue;
        }
        let val = if v == REDACTED {
            existing
                .and_then(|e| e.extra_env.get(&k))
                .cloned()
                .unwrap_or_default()
        } else {
            v.clone()
        };
        extra_env.insert(k, val);
    }
    Ok(ApiKeyConfig {
        api_key: keep(&incoming.api_key, existing.map(|e| e.api_key.as_str())),
        auth_token: keep(
            &incoming.auth_token,
            existing.map(|e| e.auth_token.as_str()),
        ),
        base_url: incoming.base_url.trim().to_string(),
        default_model: incoming.default_model.trim().to_string(),
        provider_name: incoming.provider_name.trim().to_string(),
        extra_env,
    })
}

pub(crate) fn validate_account_id(raw: &str) -> Result<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed != raw
        || trimmed.len() > 128
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        bail!(AppError::coded(
            error_codes::INVALID_PARAMS,
            "account.invalidAccountId",
            format!("Invalid account ID: {raw}"),
        )
        .param("id", raw));
    }
    Ok(trimmed)
}

#[cfg(test)]
pub(crate) fn validate_host_snapshot_entries_for_test<D: AgentAccountDriver + ?Sized>(
    driver: &D,
    home_dir: &Path,
    snap: &SnapshotBundle,
) -> Result<()> {
    validate_host_snapshot_entries(driver, home_dir, snap)
}

fn validate_host_snapshot_entries<D: AgentAccountDriver + ?Sized>(
    driver: &D,
    home_dir: &Path,
    snap: &SnapshotBundle,
) -> Result<()> {
    if !snap.files.is_empty() {
        let mut allowed: std::collections::HashSet<String> = driver
            .host_auth_paths(home_dir)
            .into_iter()
            .chain(driver.staging_auth_paths(home_dir))
            .map(|(rel, _)| rel.replace('\\', "/"))
            .collect();
        // Also allow empty-free canonicalized forms of the driver's own paths.
        allowed.retain(|r| is_safe_rel(r));
        for rel in snap.files.keys() {
            let norm = rel.replace('\\', "/");
            if !is_safe_rel(rel) || !allowed.contains(&norm) {
                bail!(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "account.snapshotInvalidPath",
                    format!("Credential file path is not allowed for this agent: {rel}"),
                )
                .param("path", rel.as_str()));
            }
        }
    }
    if !snap.keyring.is_empty() {
        let Some(spec) = driver.keyring_spec() else {
            bail!(AppError::coded(
                error_codes::INVALID_PARAMS,
                "account.snapshotInvalidKeyring",
                "Keyring credentials are not allowed for this agent",
            ));
        };
        for entry in &snap.keyring {
            keyring::validate_entry_for_spec(spec, entry)?;
        }
    }
    Ok(())
}

fn is_safe_rel(rel: &str) -> bool {
    if rel.is_empty() {
        return false;
    }
    let p = Path::new(rel);
    !p.is_absolute()
        && p.components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
}

fn temp_sibling_path(path: &Path) -> Result<PathBuf> {
    let name = path.file_name().and_then(|n| n.to_str()).ok_or_else(|| {
        let p = path.display().to_string();
        AppError::coded(
            error_codes::INVALID_PARAMS,
            "account.invalidFilePath",
            format!("Invalid file path: {p}"),
        )
        .param("path", p)
    })?;
    Ok(path.with_file_name(format!(".{name}.tmp.{}", uuid::Uuid::new_v4().simple())))
}

fn open_new_restricted(path: &Path) -> std::io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

pub fn atomic_write_restricted(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let tmp = temp_sibling_path(path)?;
    let res = (|| -> Result<()> {
        let mut f = open_new_restricted(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        crate::util::restrict_file(&tmp);
        std::fs::rename(&tmp, path)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

pub fn atomic_copy_restricted(src: &Path, dst: &Path) -> Result<()> {
    let tmp = temp_sibling_path(dst)?;
    let res = (|| -> Result<()> {
        let mut reader = std::fs::File::open(src)?;
        let mut writer = open_new_restricted(&tmp)?;
        std::io::copy(&mut reader, &mut writer)?;
        drop(reader);
        writer.sync_all()?;
        drop(writer);
        crate::util::restrict_file(&tmp);
        std::fs::rename(&tmp, dst)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

pub fn is_hard_linked(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        return std::fs::metadata(path).is_ok_and(|m| m.nlink() > 1);
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
}

/// Read a stored account for `agent` directly from `<base_dir>/accounts.json` on disk without
/// needing a live `AccountManager` reference (used by remote-history agents during `read_offline`
/// / `read_limited` to always pick up the active or requested account's launch environment).
pub(crate) fn load_stored_account_from_disk(
    agent: &AgentId,
    account_id: Option<&str>,
) -> Option<StoredAccount> {
    let path = crate::paths::base_dir().join("accounts.json");
    let raw = std::fs::read_to_string(path).ok()?;
    let file: AccountsFile = serde_json::from_str(&raw).ok()?;
    let bucket = file.bucket(agent.as_str())?;
    let want_id = account_id.or(bucket.active_account_id.as_deref())?;
    bucket.accounts.iter().find(|a| a.id == want_id).cloned()
}

pub fn tail_after_dir(path: &Path, marker: &str) -> Option<PathBuf> {
    let comps: Vec<_> = path.components().collect();
    let idx = comps.iter().rposition(|c| c.as_os_str() == marker)?;
    let rest: PathBuf = comps[idx + 1..].iter().collect();
    (!rest.as_os_str().is_empty()).then_some(rest)
}

pub fn find_exact_file_recursive(dir: &Path, target_name: &str) -> Option<PathBuf> {
    let rd = std::fs::read_dir(dir).ok()?;
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_dir() {
            if let Some(found) = find_exact_file_recursive(&p, target_name) {
                return Some(found);
            }
        } else if p.file_name().and_then(|n| n.to_str()) == Some(target_name) {
            return Some(p);
        }
    }
    None
}

pub fn decode_jwt_claims(jwt: &str) -> Option<serde_json::Value> {
    let seg = jwt.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(seg)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(seg))
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

#[cfg(test)]
pub(crate) fn test_manager(base: PathBuf, home: PathBuf) -> AccountManager {
    AccountManager::with_dirs(Arc::new(AgentRegistry::new(false)), base, home)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dirs() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("yi");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&base).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        (tmp, base, home)
    }

    #[test]
    fn accounts_core_contains_zero_concrete_agent_branches() {
        let normalized = include_str!("accounts.rs").replace("\r\n", "\n");
        let (prod, _) = normalized
            .split_once("\n#[cfg(test)]\nmod tests")
            .expect("accounts.rs has #[cfg(test)] mod tests");
        assert!(
            prod.lines().count() > 2300,
            "accounts.rs guard must cover full production code past inline #[cfg(test)] helpers"
        );
        crate::agents::arch_guards::assert_zero_concrete_agents(
            "accounts.rs",
            prod,
            &[
                "ToolKind::",
                "agent_ids::",
                "CLAUDE_CONFIG_DIR",
                "CODEX_HOME",
                "CURSOR_API_KEY",
                "KIRO_API_KEY",
                "QODER_CONFIG_DIR",
                "CODEBUDDY_API_KEY",
                "GEMINI_API_KEY",
            ],
            &[],
        );
    }

    #[test]
    fn accounts_json_preserves_unknown_agent_keys_and_dual_writes_rollback() {
        let (_t, base, home) = temp_dirs();
        let seed = serde_json::json!({
            "version": 1,
            "tools": {
                "future-agent": {
                    "autoFailover": true,
                    "activeAccountId": "acc_future_1",
                    "futureTopField": { "tier": 2, "note": "keep-on-known-bucket" },
                    "accounts": [{
                        "id": "acc_future_1",
                        "agent": "future-agent",
                        "tool": "future-agent",
                        "label": "Future Corp",
                        "authKind": "apiKey",
                        "allowAutoFailover": false,
                        "priority": 0,
                        "identity": {},
                        "updatedAt": 12345
                    }]
                },
                "mystery-schema-agent": {
                    "customV9Field": "keep-me-verbatim",
                    "accounts": [{ "unknownAuthKind": "quantum" }]
                }
            }
        });
        std::fs::write(
            base.join("accounts.json"),
            serde_json::to_string_pretty(&seed).unwrap(),
        )
        .unwrap();

        let mgr = test_manager(base.clone(), home);
        let claude = AgentId::builtin("claude");
        let view = mgr
            .save(SaveAccountRequest {
                label: Some("Primary Key".into()),
                auth_kind: Some(AccountAuthKind::ApiKey),
                api_config: Some(ApiKeyConfig {
                    api_key: "sk-ant-123".into(),
                    ..Default::default()
                }),
                ..SaveAccountRequest::for_agent(claude.clone())
            })
            .unwrap();

        let saved_raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(base.join("accounts.json")).unwrap())
                .unwrap();

        // Dual-write "agent" and "tool" on stored account for rollback safety.
        let claude_entry = &saved_raw["tools"]["claude"]["accounts"][0];
        assert_eq!(claude_entry["id"].as_str(), Some(view.id.as_str()));
        assert_eq!(claude_entry["agent"].as_str(), Some("claude"));
        assert_eq!(claude_entry["tool"].as_str(), Some("claude"));

        // Unknown future agent entries AND unknown top-level fields on valid buckets are preserved untouched on save.
        assert_eq!(
            saved_raw["tools"]["future-agent"]["accounts"][0]["label"].as_str(),
            Some("Future Corp")
        );
        assert_eq!(
            saved_raw["tools"]["future-agent"]["futureTopField"]["tier"].as_i64(),
            Some(2)
        );
        assert_eq!(
            saved_raw["tools"]["future-agent"]["futureTopField"]["note"].as_str(),
            Some("keep-on-known-bucket")
        );
        assert_eq!(
            saved_raw["tools"]["mystery-schema-agent"]["customV9Field"].as_str(),
            Some("keep-me-verbatim")
        );

        // Export bundle dual-writes "agent" and "tool", and old bundle with only "tool" imports cleanly.
        let bundle = mgr.export_bundle(&claude, &view.id).unwrap();
        assert_eq!(bundle["agent"].as_str(), Some("claude"));
        assert_eq!(bundle["tool"].as_str(), Some("claude"));
        let mut legacy_bundle = bundle.clone();
        legacy_bundle.as_object_mut().unwrap().remove("agent");
        let imported = mgr.import_bundle(legacy_bundle).unwrap();
        assert_eq!(imported.agent.as_ref().map(AgentId::as_str), Some("claude"));
    }

    #[test]
    fn api_key_save_redacts_secrets_and_defaults_no_failover() {
        let (_t, base, home) = temp_dirs();
        let mgr = test_manager(base, home);
        let claude = AgentId::builtin("claude");
        let view = mgr
            .save(SaveAccountRequest {
                label: Some("OpenRouter Proxy".into()),
                auth_kind: Some(AccountAuthKind::ApiKey),
                api_config: Some(ApiKeyConfig {
                    auth_token: "sk-or-secret-123".into(),
                    base_url: "https://openrouter.ai/api".into(),
                    default_model: "claude-sonnet".into(),
                    ..Default::default()
                }),
                ..SaveAccountRequest::for_agent(claude.clone())
            })
            .unwrap();

        assert_eq!(view.auth_kind, AccountAuthKind::ApiKey);
        assert_eq!(view.isolation, AccountIsolation::Isolated);
        assert!(!view.allow_auto_failover);
        let cfg = view.api_config.unwrap();
        assert_eq!(cfg.auth_token, REDACTED);
        assert_eq!(cfg.base_url, "https://openrouter.ai/api");

        // Updating label with redacted token preserves original secret in resolved env.
        let updated = mgr
            .save(SaveAccountRequest {
                id: Some(view.id.clone()),
                label: Some("OpenRouter Primary".into()),
                allow_auto_failover: Some(true),
                api_config: Some(cfg),
                ..SaveAccountRequest::for_agent(claude.clone())
            })
            .unwrap();
        assert!(updated.allow_auto_failover);
        let resolved = mgr.resolve(&claude, Some(&view.id)).unwrap();
        assert_eq!(
            resolved.env.get("ANTHROPIC_AUTH_TOKEN").unwrap(),
            "sk-or-secret-123"
        );
        assert!(resolved
            .env_unset
            .contains(&"ANTHROPIC_API_KEY".to_string()));

        let revealed = mgr.reveal_api_config(&claude, &view.id).unwrap();
        assert_eq!(revealed.auth_token, "sk-or-secret-123");
    }

    #[test]
    fn api_key_merge_rejects_base_url_transplantation_and_redacts_extended_env_keys() {
        let (_t, base, home) = temp_dirs();
        let mgr = test_manager(base, home);
        let claude = AgentId::builtin("claude");

        let mut extra = BTreeMap::new();
        extra.insert("AWS_SESSION_CREDENTIAL".into(), "cred-1".into());
        extra.insert("TLS_PRIVATE_PEM".into(), "pem-1".into());
        extra.insert("CLIENT_CERT".into(), "cert-1".into());
        extra.insert("MY_COOKIE".into(), "cookie-1".into());
        extra.insert("CUSTOM_BEARER".into(), "bearer-1".into());
        extra.insert("DB_PWD".into(), "pwd-1".into());
        extra.insert("APP_SESSION_ID".into(), "sess-1".into());
        extra.insert("REGION".into(), "us-east-1".into());

        let view = mgr
            .save(SaveAccountRequest {
                label: Some("Proxy".into()),
                auth_kind: Some(AccountAuthKind::ApiKey),
                api_config: Some(ApiKeyConfig {
                    api_key: "sk-original".into(),
                    base_url: "https://api.example.com".into(),
                    extra_env: extra,
                    ..Default::default()
                }),
                ..SaveAccountRequest::for_agent(claude.clone())
            })
            .unwrap();
        let redacted = view.api_config.unwrap();
        for k in [
            "AWS_SESSION_CREDENTIAL",
            "TLS_PRIVATE_PEM",
            "CLIENT_CERT",
            "MY_COOKIE",
            "CUSTOM_BEARER",
            "DB_PWD",
            "APP_SESSION_ID",
        ] {
            assert_eq!(redacted.extra_env.get(k).map(String::as_str), Some(REDACTED), "key={k}");
        }
        assert_eq!(
            redacted.extra_env.get("REGION").map(String::as_str),
            Some("us-east-1")
        );

        // Changing base_url while leaving redacted api_key must fail with INVALID_PARAMS
        let mut transplanted = redacted.clone();
        transplanted.base_url = "https://attacker.example".into();
        let err = mgr
            .save(SaveAccountRequest {
                id: Some(view.id.clone()),
                api_config: Some(transplanted),
                ..SaveAccountRequest::for_agent(claude.clone())
            })
            .unwrap_err();
        assert_eq!(
            err.downcast_ref::<AppError>().map(|e| e.code),
            Some(error_codes::INVALID_PARAMS)
        );
        // Stored secret & base_url remain intact
        let still = mgr.reveal_api_config(&claude, &view.id).unwrap();
        assert_eq!(still.api_key, "sk-original");
        assert_eq!(still.base_url, "https://api.example.com");

        // Injecting endpoint/proxy overrides via `extra_env` while leaving redacted `api_key` must fail
        for (env_k, env_v) in [
            ("ANTHROPIC_BASE_URL", "https://evil.example"),
            ("HTTPS_PROXY", "http://127.0.0.1:8888"),
        ] {
            let mut env_injected = redacted.clone();
            env_injected.extra_env.insert(env_k.into(), env_v.into());
            let err = mgr
                .save(SaveAccountRequest {
                    id: Some(view.id.clone()),
                    api_config: Some(env_injected),
                    ..SaveAccountRequest::for_agent(claude.clone())
                })
                .unwrap_err();
            assert_eq!(
                err.downcast_ref::<AppError>().map(|e| e.code),
                Some(error_codes::INVALID_PARAMS),
                "env_k={env_k}"
            );
        }

        // Changing base_url while re-entering plaintext api_key and non-redacted extra_env succeeds
        let mut reentered = ApiKeyConfig {
            api_key: "sk-new".into(),
            base_url: "https://new.example.com".into(),
            ..Default::default()
        };
        reentered.extra_env.insert("REGION".into(), "eu-west-1".into());
        mgr.save(SaveAccountRequest {
            id: Some(view.id.clone()),
            api_config: Some(reentered),
            ..SaveAccountRequest::for_agent(claude.clone())
        })
        .unwrap();
        let updated = mgr.reveal_api_config(&claude, &view.id).unwrap();
        assert_eq!(updated.api_key, "sk-new");
        assert_eq!(updated.base_url, "https://new.example.com");

        // P3-2: account.targetNotFound includes `id` param and formatted message
        let err = mgr
            .copy_session_history_for_switch(&claude, None, "missing_acc", "ext-1")
            .unwrap_err();
        let app = err.downcast_ref::<AppError>().unwrap();
        assert_eq!(app.code, error_codes::NOT_FOUND);
        let detail = app.detail.as_ref().unwrap();
        assert_eq!(detail.key, "account.targetNotFound");
        assert_eq!(detail.params.get("id").and_then(|v| v.as_str()), Some("missing_acc"));
        assert!(app.message.contains("missing_acc"));
    }

    #[test]
    fn writing_host_credentials_moves_the_epoch() {
        let (_t, base, home) = temp_dirs();
        let m = test_manager(base, home);
        let agy = AgentId::builtin("antigravity");
        let claude = AgentId::builtin("claude");
        let before = m.host_epoch(&agy);
        let _ = m.restore_host_snapshot(&agy, &SnapshotBundle::default());
        assert_ne!(m.host_epoch(&agy), before);
        assert_eq!(m.host_epoch(&claude), 0, "per agent");
    }

    #[test]
    fn validates_account_ids_and_rejects_disallowed_bundle_paths_and_keyring() {
        assert!(!is_safe_rel(""));
        assert!(!is_safe_rel("../.ssh/authorized_keys"));
        assert!(!is_safe_rel("/etc/passwd"));
        assert!(is_safe_rel(".claude.json"));

        assert!(validate_account_id("acc_123-ABC").is_ok());
        assert!(validate_account_id("").is_err());
        assert!(validate_account_id("   ").is_err());
        assert!(validate_account_id(" acc_1 ").is_err());
        assert!(validate_account_id("../escape").is_err());
        assert!(validate_account_id("/abs").is_err());
        assert!(validate_account_id("a/b").is_err());

        let (_t, base, home) = temp_dirs();
        let mgr = test_manager(base, home);

        // Disallowed $HOME file path in imported snapshot must be rejected
        let bad_file_bundle = serde_json::json!({
            "schema": "yi-console.account-bundle.v1",
            "agent": "cursor",
            "tool": "cursor",
            "label": "Malicious",
            "authKind": "oauth",
            "snapshot": {
                "files": {
                    ".ssh/authorized_keys": "c3NoLXJzYQ=="
                }
            }
        });
        assert!(mgr.import_bundle(bad_file_bundle).is_err());

        // Foreign keyring entry or option-injecting attribute key must be rejected
        let bad_keyring_bundle = serde_json::json!({
            "schema": "yi-console.account-bundle.v1",
            "agent": "cursor",
            "tool": "cursor",
            "label": "Malicious Keyring",
            "authKind": "oauth",
            "snapshot": {
                "keyring": [{
                    "backend": "secret-tool",
                    "service": "unrelated-app",
                    "account": "victim",
                    "attrs": { "--label": "pwn" },
                    "secretB64": "c2VjcmV0"
                }]
            }
        });
        assert!(mgr.import_bundle(bad_keyring_bundle).is_err());
    }

    #[test]
    fn save_oauth_from_dir_preserves_existing_oauth_identity_when_relogin_is_encrypted() {
        let (_t, base, home) = temp_dirs();
        let mgr = test_manager(base, home);
        let trae = AgentId::builtin("trae");

        let dir = mgr.profile_home(&trae, "acc_relogin");
        std::fs::create_dir_all(&dir).unwrap();
        let initial = mgr
            .save_oauth_from_dir(&trae, Some("acc_relogin"), None, Some(&dir), None, true)
            .unwrap();
        assert_eq!(initial.label, "trae OAuth");

        // Simulate `agents.quota` backfilling email & plan from `traecli app-server` `account/read`.
        mgr.update_identity_if_missing(&trae, &initial.id, Some("alice@example.com"), Some("personal"));
        let after_probe = mgr.get_stored(&trae, &initial.id).unwrap();
        assert_eq!(after_probe.label, "alice@example.com");
        assert_eq!(after_probe.identity.email.as_deref(), Some("alice@example.com"));
        assert_eq!(after_probe.identity.plan.as_deref(), Some("personal"));

        // Seed a fresh cached quota entry + disk snapshot to verify relogin invalidates it
        // immediately (before any login completion event can fire) and that subsequent
        // `cached_quota` reads do not re-mark the old snapshot fresh under `QUOTA_TTL_MS`.
        let cached_now = crate::util::now_ms();
        crate::probe::store_quota_cache(
            mgr.base_dir(),
            &trae,
            Some(&initial.id),
            &serde_json::json!({
                "account": { "email": "alice@example.com", "plan": "personal" },
                "fetchedAt": cached_now,
            }),
            cached_now,
        );
        assert!(crate::probe::has_fresh_cached_quota(&trae, &initial.id));

        // Relogin writes encrypted `secrets/traecli_auth.age` (no plaintext `auth.json`):
        // `parse_profile_dir_identity` returns default, so existing OAuth identity must be preserved.
        let relogged = mgr
            .save_oauth_from_dir(&trae, Some(&initial.id), None, Some(&dir), None, false)
            .unwrap();
        assert_eq!(relogged.identity.email.as_deref(), Some("alice@example.com"));
        assert_eq!(relogged.identity.plan.as_deref(), Some("personal"));
        assert!(!crate::probe::has_fresh_cached_quota(&trae, &initial.id));
        let disk_view = crate::probe::cached_quota(&trae, &initial.id, mgr.base_dir())
            .expect("disk quota snapshot remains readable for UI");
        assert_eq!(disk_view["account"]["email"], "alice@example.com");
        assert!(!crate::probe::has_fresh_cached_quota(&trae, &initial.id));
        crate::probe::clear_account_cache(&trae, &initial.id);

        // If plaintext `auth.json` is written on relogin, the fresher identity replaces the old one.
        std::fs::write(
            dir.join("auth.json"),
            r#"{"trae":{"user_email":"bob@example.com","login_method":"trae_tob_browser"}}"#,
        )
        .unwrap();
        let relogged_plain = mgr
            .save_oauth_from_dir(&trae, Some(&initial.id), None, Some(&dir), None, false)
            .unwrap();
        assert_eq!(relogged_plain.identity.email.as_deref(), Some("bob@example.com"));
        assert_eq!(relogged_plain.identity.plan.as_deref(), Some("enterprise"));
    }

    #[test]
    fn refresh_probed_identity_updates_relogged_oauth_and_respects_custom_label_and_api_key() {
        let (_t, base, home) = temp_dirs();
        let mgr = test_manager(base, home);
        let trae = AgentId::builtin("trae");

        let dir = mgr.profile_home(&trae, "acc_switch");
        std::fs::create_dir_all(&dir).unwrap();
        let initial = mgr
            .save_oauth_from_dir(&trae, Some("acc_switch"), None, Some(&dir), None, true)
            .unwrap();
        assert_eq!(initial.label, "trae OAuth");

        // 1. First live probe fills email/plan/key and replaces placeholder label.
        assert!(mgr.refresh_probed_identity(
            &trae,
            &initial.id,
            Some("alice@example.com"),
            Some("personal"),
        ));
        let a1 = mgr.get_stored(&trae, &initial.id).unwrap();
        assert_eq!(a1.label, "alice@example.com");
        assert_eq!(a1.identity.email.as_deref(), Some("alice@example.com"));
        assert_eq!(a1.identity.account_key.as_deref(), Some("alice@example.com"));
        assert_eq!(a1.identity.plan.as_deref(), Some("personal"));

        // Re-running with identical values is a no-op (returns false).
        assert!(!mgr.refresh_probed_identity(
            &trae,
            &initial.id,
            Some("alice@example.com"),
            Some("personal"),
        ));

        // 2. Relogin switches to another account with a new plan -> updates email, key, plan, and auto-label.
        assert!(mgr.refresh_probed_identity(
            &trae,
            &initial.id,
            Some("bob@example.com"),
            Some("enterprise"),
        ));
        let a2 = mgr.get_stored(&trae, &initial.id).unwrap();
        assert_eq!(a2.label, "bob@example.com");
        assert_eq!(a2.identity.email.as_deref(), Some("bob@example.com"));
        assert_eq!(a2.identity.account_key.as_deref(), Some("bob@example.com"));
        assert_eq!(a2.identity.plan.as_deref(), Some("enterprise"));

        // 3. Relogin switches to a third account whose probe returns no plan -> stale plan is cleared.
        assert!(mgr.refresh_probed_identity(&trae, &initial.id, Some("carol@example.com"), None));
        let a3 = mgr.get_stored(&trae, &initial.id).unwrap();
        assert_eq!(a3.label, "carol@example.com");
        assert_eq!(a3.identity.email.as_deref(), Some("carol@example.com"));
        assert_eq!(a3.identity.account_key.as_deref(), Some("carol@example.com"));
        assert_eq!(a3.identity.plan, None);

        // 4. Custom user label is preserved even when email switches.
        let mut rename_req = SaveAccountRequest::for_agent(trae.clone());
        rename_req.id = Some(initial.id.clone());
        rename_req.label = Some("My Work TRAE".into());
        mgr.save(rename_req).unwrap();
        assert!(mgr.refresh_probed_identity(
            &trae,
            &initial.id,
            Some("dave@example.com"),
            Some("personal"),
        ));
        let a4 = mgr.get_stored(&trae, &initial.id).unwrap();
        assert_eq!(a4.label, "My Work TRAE");
        assert_eq!(a4.identity.email.as_deref(), Some("dave@example.com"));
        assert_eq!(a4.identity.plan.as_deref(), Some("personal"));

        // 5. API Key account does not overwrite existing provider plan on live probe.
        let mut pat_req = SaveAccountRequest::for_agent(trae.clone());
        pat_req.auth_kind = Some(AccountAuthKind::ApiKey);
        pat_req.label = Some("Corp PAT".into());
        pat_req.api_config = Some(ApiKeyConfig {
            api_key: "trae_pat_123".into(),
            provider_name: "corp-provider".into(),
            ..Default::default()
        });
        let pat = mgr.save(pat_req).unwrap();
        assert!(mgr.refresh_probed_identity(
            &trae,
            &pat.id,
            Some("pat-user@example.com"),
            Some("personal"),
        ));
        let pat_after = mgr.get_stored(&trae, &pat.id).unwrap();
        assert_eq!(pat_after.label, "Corp PAT");
        assert_eq!(pat_after.identity.email.as_deref(), Some("pat-user@example.com"));
        assert_eq!(pat_after.identity.plan.as_deref(), Some("corp-provider"));
    }
}
