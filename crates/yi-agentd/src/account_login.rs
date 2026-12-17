//! In-app OAuth / device-code / interactive CLI login orchestrator.
//!
//! Spawns native CLI login flows provided by `AgentAccountDriver` or `AgentProviderAuth`,
//! strips ANSI sequences, extracts OAuth URLs and device codes for headless/remote users,
//! accepts pasted callback URLs or codes via RPC, and rolls back `HostActive` snapshots /
//! global OS keyring entries automatically on failure or cancellation.
//!
//! Architecture invariant: this core module contains zero concrete agent branches or names.

use crate::accounts::{AccountManager, LoginTransport};
use crate::agents::{AgentRegistry, AiAgent};
use crate::keyring::KeyringEntry;
use anyhow::{bail, Result};
use portable_pty::{native_pty_system, CommandBuilder, MasterPty, PtySize};
use regex::Regex;
use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use yi_proto::{
    error_codes, AccountAuthKind, AccountIsolation, AccountLoginUpdate, AccountProfileView,
    AgentId, AppError, DaemonSettings, ErrorDetail,
};

fn err_detail(e: &anyhow::Error) -> Option<ErrorDetail> {
    e.chain()
        .find_map(|c| c.downcast_ref::<AppError>())
        .and_then(|a| a.detail.clone())
}

pub struct StartLoginRequest {
    pub agent: AgentId,
    pub mode: Option<String>,
    pub account_id: Option<String>,
    pub label: Option<String>,
}

pub type LoginEmitFn = Arc<dyn Fn(AccountLoginUpdate) + Send + Sync>;
pub type AccountsChangedFn = Arc<dyn Fn(&AgentId, Option<String>, bool) + Send + Sync>;

struct RunningHandles {
    cancel_fn: Option<Box<dyn FnOnce() + Send>>,
    stdin_tx: Option<mpsc::Sender<String>>,
    pty_master: Option<Box<dyn MasterPty + Send>>,
}

struct LoginJob {
    agent: AgentId,
    agent_ref: Arc<dyn AiAgent>,
    target_account_id: Option<String>,
    staging_id: String,
    staging_dir: Option<PathBuf>,
    cleanup_dir_on_abort: bool,
    /// HostActive agents: the home the CLI signs in under (HOME / USERPROFILE / APPDATA... point here), so the
    /// host's own login is never touched while the user signs in.
    login_home: Option<PathBuf>,
    /// Global keyring backup captured before sign-in when `driver.login_writes_global_keyring()` is true.
    keyring_backup: Mutex<Option<Vec<KeyringEntry>>>,
    /// Processes the sign-in CLI started (e.g. a browser it opened), ended with the staging home on Windows.
    spawned: Arc<Mutex<Vec<u32>>>,
    /// One-shot automatic PTY prompt answers `(lowercase substring needle, answer line)`.
    auto_answers: Mutex<Vec<(String, String)>>,
    /// Non-empty automatic PTY replies already sent, so their echo is skipped during URL extraction.
    auto_sent_echoes: Mutex<Vec<String>>,
    /// Non-empty sensitive user inputs submitted via `send_input` (e.g. OAuth `code#state`), withheld from output logs.
    submitted_inputs: Mutex<Vec<String>>,
    state: Mutex<AccountLoginUpdate>,
    handles: Mutex<RunningHandles>,
}

pub struct LoginManager {
    accounts: Arc<AccountManager>,
    agents: Arc<AgentRegistry>,
    jobs: Mutex<HashMap<String, Arc<LoginJob>>>,
}

impl LoginManager {
    pub fn new(accounts: Arc<AccountManager>, agents: Arc<AgentRegistry>) -> Self {
        Self {
            accounts,
            agents,
            jobs: Mutex::new(HashMap::new()),
        }
    }

    pub fn active_jobs(&self, agent_filter: Option<&AgentId>) -> Vec<AccountLoginUpdate> {
        let g = self.jobs.lock().unwrap();
        g.values()
            .filter(|j| agent_filter.map_or(true, |a| a == &j.agent))
            .map(|j| j.state.lock().unwrap().clone())
            .collect()
    }

    pub fn start(
        self: &Arc<Self>,
        req: StartLoginRequest,
        settings: &DaemonSettings,
        emit: LoginEmitFn,
        on_changed: AccountsChangedFn,
    ) -> Result<AccountLoginUpdate> {
        let Some(agent_ref) = self.agents.builtin(&req.agent).cloned() else {
            bail!(AppError::unsupported(
                "account.loginUnsupported",
                "This tool does not support account login",
            ));
        };
        let Some(driver) = agent_ref.accounts() else {
            bail!(AppError::unsupported(
                "account.loginUnsupported",
                "This tool does not support account login",
            ));
        };
        let cap = driver.driver_capabilities();
        if !cap.supports_interactive_login && !cap.supports_device_auth {
            bail!(AppError::unsupported(
                "account.noStandaloneLoginCommand",
                format!(
                    "{} has no standalone login command; sign in via terminal and use Capture Current Login to add the account",
                    req.agent.as_str()
                ),
            )
            .param("tool", req.agent.as_str())
            .param("agent", req.agent.as_str()));
        }
        let program = agent_ref.resolve_program(settings).map_err(|_| {
            AppError::coded(
                error_codes::NOT_FOUND,
                "account.executableNotFound",
                format!("Executable for {} not found", req.agent.as_str()),
            )
            .param("tool", req.agent.as_str())
            .param("agent", req.agent.as_str())
        })?;
        let isolation = driver.effective_isolation(AccountAuthKind::Oauth);

        let target_account_id = match req.account_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => {
                let valid = crate::accounts::validate_account_id(raw)?;
                if self.accounts.get_stored(&req.agent, valid).is_none() {
                    bail!(AppError::coded(
                        error_codes::NOT_FOUND,
                        "account.notFound",
                        format!("Account not found: {valid}"),
                    )
                    .param("id", valid));
                }
                Some(valid.to_string())
            }
            None => None,
        };

        let mode = req
            .mode
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| driver.default_login_mode().to_string());
        let job_id = format!("login_{}", AccountManager::new_account_id());
        let staging_id = target_account_id
            .clone()
            .unwrap_or_else(AccountManager::new_account_id);
        let cleanup_dir_on_abort = target_account_id.is_none();

        let (staging_dir, login_home) = if isolation == AccountIsolation::Isolated {
            (Some(self.accounts.profile_home(&req.agent, &staging_id)), None)
        } else {
            (
                None,
                Some(
                    self.accounts
                        .account_dir(&req.agent, &staging_id)
                        .join("login-home"),
                ),
            )
        };

        let init_state = AccountLoginUpdate {
            job_id: job_id.clone(),
            agent: Some(req.agent.clone()),
            tool: req.agent.legacy_tool_fallback(),
            account_id: target_account_id.clone(),
            mode: mode.clone(),
            running: true,
            ok: None,
            url: None,
            code: None,
            prompt: None,
            input_error: None,
            needs_input: false,
            output: Vec::new(),
            error: None,
            error_detail: None,
            expires_at: None,
            provider_id: None,
        };

        let job = Arc::new(LoginJob {
            agent: req.agent.clone(),
            agent_ref: agent_ref.clone(),
            target_account_id,
            staging_id,
            staging_dir: staging_dir.clone(),
            cleanup_dir_on_abort,
            login_home: login_home.clone(),
            keyring_backup: Mutex::new(None),
            spawned: Arc::new(Mutex::new(Vec::new())),
            auto_answers: Mutex::new(Vec::new()),
            auto_sent_echoes: Mutex::new(Vec::new()),
            submitted_inputs: Mutex::new(Vec::new()),
            state: Mutex::new(init_state.clone()),
            handles: Mutex::new(RunningHandles {
                cancel_fn: None,
                stdin_tx: None,
                pty_master: None,
            }),
        });

        // Atomically check HostActive exclusivity and reserve the job slot before touching
        // login-home or capturing the global keyring backup (prevents TOCTOU races).
        {
            let mut g = self.jobs.lock().unwrap();
            if isolation == AccountIsolation::HostActive
                && g.values()
                    .any(|j| j.agent == req.agent && j.state.lock().unwrap().running)
            {
                bail!(AppError::busy(
                    "account.loginAlreadyRunning",
                    format!(
                        "A login flow for {} is already in progress; finish or cancel it first",
                        req.agent.as_str()
                    ),
                )
                .param("tool", req.agent.as_str())
                .param("agent", req.agent.as_str()));
            }
            g.insert(job_id.clone(), job.clone());
        }

        let setup_res: Result<()> = (|| {
            if let Some(ref dir) = staging_dir {
                std::fs::create_dir_all(dir)?;
                driver.prepare_login_staging(dir)?;
            } else if let Some(ref home) = login_home {
                let _ = std::fs::remove_dir_all(home);
                for sub in [
                    "AppData/Roaming",
                    "AppData/Local",
                    "Library/Application Support",
                    ".local/share",
                    ".config",
                ] {
                    std::fs::create_dir_all(home.join(sub))?;
                }
                if driver.login_writes_global_keyring() {
                    let backup = driver
                        .keyring_spec()
                        .map(|s| crate::keyring::snapshot(s).unwrap_or_default());
                    *job.keyring_backup.lock().unwrap() = backup;
                }
            }
            Ok(())
        })();
        if let Err(err) = setup_res {
            job.state.lock().unwrap().running = false;
            self.jobs.lock().unwrap().remove(&job_id);
            return Err(err);
        }

        emit(init_state.clone());

        let mgr = self.clone();
        let label = req.label;
        std::thread::spawn(move || {
            mgr.run_job(job, program, mode, label, emit, on_changed);
        });

        Ok(init_state)
    }

    /// Start an in-app OAuth / device-code login flow for a multi-provider agent (`AgentProviderAuth`).
    pub fn start_provider_login(
        self: &Arc<Self>,
        agent: &AgentId,
        provider_id: &str,
        method: &str,
        answers: BTreeMap<String, String>,
        settings: &DaemonSettings,
        emit: LoginEmitFn,
        on_changed: AccountsChangedFn,
    ) -> Result<AccountLoginUpdate> {
        let Some(agent_ref) = self.agents.builtin(agent).cloned() else {
            bail!(crate::provider_auth::err_provider_auth_unsupported(
                agent.as_str()
            ));
        };
        let Some(pa) = agent_ref.provider_auth() else {
            bail!(crate::provider_auth::err_provider_auth_unsupported(
                agent.as_str()
            ));
        };
        let pid = crate::provider_auth::validate_cli_token(provider_id, "providerId")?;
        let meth = crate::provider_auth::validate_cli_token(method, "method")?;
        let mut clean_answers = BTreeMap::new();
        for (k, v) in answers {
            let ck = crate::provider_auth::validate_cli_token(&k, "answers")?;
            let cv = crate::provider_auth::validate_provider_answer_value(&v, &ck)?;
            clean_answers.insert(ck, cv);
        }
        let launch = pa.prepare_login(&pid, &meth, &clean_answers)?;
        let program = agent_ref.resolve_program(settings).map_err(|_| {
            AppError::coded(
                error_codes::NOT_FOUND,
                "account.executableNotFound",
                format!("Executable for {} not found", agent.as_str()),
            )
            .param("tool", agent.as_str())
            .param("agent", agent.as_str())
        })?;

        let job_id = uuid::Uuid::new_v4().to_string();
        let init_state = AccountLoginUpdate {
            job_id: job_id.clone(),
            agent: Some(agent.clone()),
            tool: agent.legacy_tool_fallback(),
            account_id: None,
            mode: meth,
            running: true,
            ok: None,
            url: None,
            code: None,
            prompt: None,
            input_error: None,
            needs_input: false,
            output: Vec::new(),
            error: None,
            error_detail: None,
            expires_at: None,
            provider_id: Some(pid),
        };

        let job = Arc::new(LoginJob {
            agent: agent.clone(),
            agent_ref,
            target_account_id: None,
            staging_id: job_id.clone(),
            staging_dir: None,
            cleanup_dir_on_abort: false,
            login_home: None,
            keyring_backup: Mutex::new(None),
            spawned: Arc::new(Mutex::new(Vec::new())),
            auto_answers: Mutex::new(launch.auto_answers),
            auto_sent_echoes: Mutex::new(Vec::new()),
            submitted_inputs: Mutex::new(Vec::new()),
            state: Mutex::new(init_state.clone()),
            handles: Mutex::new(RunningHandles {
                cancel_fn: None,
                stdin_tx: None,
                pty_master: None,
            }),
        });

        // Atomically verify no overlapping login is running and register the new job under one lock.
        {
            let mut g = self.jobs.lock().unwrap();
            if g.values()
                .any(|j| j.agent == *agent && j.state.lock().unwrap().running)
            {
                bail!(AppError::coded(
                    error_codes::CONFLICT,
                    "account.loginAlreadyRunning",
                    format!(
                        "A login flow is already running for {}; finish or cancel it first",
                        agent.as_str()
                    ),
                )
                .param("tool", agent.as_str())
                .param("agent", agent.as_str()));
            }
            g.insert(job_id, job.clone());
        }
        emit(init_state.clone());

        let mgr = self.clone();
        let args = launch.args;
        std::thread::spawn(move || {
            mgr.run_provider_job(job, program, args, emit, on_changed);
        });

        Ok(init_state)
    }

    fn run_provider_job(
        &self,
        job: Arc<LoginJob>,
        program: PathBuf,
        args: Vec<String>,
        emit: LoginEmitFn,
        on_changed: AccountsChangedFn,
    ) {
        let res = self.run_pty(&job, &program, &args, &[], &[], &emit);
        match res {
            Ok(()) => {
                let updated = {
                    let mut st = job.state.lock().unwrap();
                    if !st.running {
                        return;
                    }
                    st.running = false;
                    st.ok = Some(true);
                    st.needs_input = false;
                    st.input_error = None;
                    st.error = None;
                    st.error_detail = None;
                    st.clone()
                };
                emit(updated);
                on_changed(&job.agent, None, false);
            }
            Err(err) => {
                let updated = {
                    let mut st = job.state.lock().unwrap();
                    if !st.running {
                        return;
                    }
                    st.running = false;
                    st.ok = Some(false);
                    st.needs_input = false;
                    st.input_error = None;
                    st.error = Some(err.to_string());
                    st.error_detail = err_detail(&err);
                    st.clone()
                };
                emit(updated);
            }
        }
    }

    pub fn send_input(
        &self,
        job_id: &str,
        input: &str,
        emit: LoginEmitFn,
    ) -> Result<AccountLoginUpdate> {
        let job = self
            .jobs
            .lock()
            .unwrap()
            .get(job_id)
            .cloned()
            .ok_or_else(|| {
                AppError::coded(
                    error_codes::NOT_FOUND,
                    "account.loginJobNotFoundOrEnded",
                    format!("Login job {job_id} does not exist or has already ended"),
                )
                .param("jobId", job_id)
            })?;
        let tx = job
            .handles
            .lock()
            .unwrap()
            .stdin_tx
            .clone()
            .ok_or_else(|| {
                AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "account.loginInputNotSupported",
                    "This login job does not accept text input or is already closed",
                )
            })?;
        // Record submitted sensitive text before writing to PTY so echoed codes (e.g. `code#state`)
        // are never stored in `output` or broadcast over `EV_ACCOUNT_LOGIN`.
        let trimmed = input.trim();
        if !trimmed.is_empty() {
            job.submitted_inputs
                .lock()
                .unwrap()
                .push(trimmed.to_string());
        }
        // Clear `needs_input` and emit BEFORE writing to PTY so a fast local validation error +
        // re-prompt from `read_stream_chunks` can never be overwritten by this submission update.
        let (prev_needs_input, prev_prompt, prev_input_error, updated) = {
            let mut st = job.state.lock().unwrap();
            let prev = (st.needs_input, st.prompt.clone(), st.input_error.clone());
            st.needs_input = false;
            st.prompt = None;
            st.input_error = None;
            (prev.0, prev.1, prev.2, st.clone())
        };
        emit(updated.clone());
        if tx.send(input.to_string()).is_err() {
            let restored = {
                let mut st = job.state.lock().unwrap();
                if st.running {
                    st.needs_input = prev_needs_input;
                    st.prompt = prev_prompt;
                    st.input_error = prev_input_error;
                    Some(st.clone())
                } else {
                    None
                }
            };
            if let Some(r) = restored {
                emit(r);
            }
            bail!(AppError::disconnected(
                "account.loginInputClosed",
                "Login process closed its input stream",
            ));
        }
        Ok(updated)
    }

    pub fn cancel(&self, job_id: &str, emit: LoginEmitFn) -> Result<AccountLoginUpdate> {
        let job = self
            .jobs
            .lock()
            .unwrap()
            .get(job_id)
            .cloned()
            .ok_or_else(|| {
                AppError::coded(
                    error_codes::NOT_FOUND,
                    "account.loginJobNotFound",
                    format!("Login job {job_id} not found"),
                )
                .param("jobId", job_id)
            })?;
        // Mark cancelled before taking cancel_fn so run_pty/run_piped cannot miss cancellation after installing cancel_fn.
        let updated = {
            let mut st = job.state.lock().unwrap();
            if st.running {
                st.running = false;
                st.ok = Some(false);
                st.needs_input = false;
                st.input_error = None;
                st.error = Some("Login cancelled".to_string());
                st.error_detail = Some(ErrorDetail::new("account.loginCancelled"));
            }
            st.clone()
        };
        let cancel_fn = job.handles.lock().unwrap().cancel_fn.take();
        if let Some(f) = cancel_fn {
            f();
        }
        self.restore_on_abort(&job);
        emit(updated.clone());
        Ok(updated)
    }

    fn restore_on_abort(&self, job: &LoginJob) {
        self.restore_host_keyring(job);
        if let Some(home) = &job.login_home {
            let url = job.state.lock().unwrap().url.clone();
            remove_login_home(home, &job.spawned, url.as_deref());
        }
        if job.cleanup_dir_on_abort {
            let dir = self.accounts.account_dir(&job.agent, &job.staging_id);
            if dir.exists() {
                let _ = std::fs::remove_dir_all(&dir);
            }
        }
    }

    fn run_job(
        &self,
        job: Arc<LoginJob>,
        program: PathBuf,
        mode: String,
        label: Option<String>,
        emit: LoginEmitFn,
        on_changed: AccountsChangedFn,
    ) {
        let cmd_spec = match job.agent_ref.accounts() {
            Some(driver) => driver.login_command(&mode, job.staging_dir.as_deref()),
            None => {
                self.restore_on_abort(&job);
                return;
            }
        };
        let res = match cmd_spec.transport {
            LoginTransport::Piped => self.run_piped(
                &job,
                &program,
                &cmd_spec.args,
                &cmd_spec.env_set,
                &cmd_spec.env_unset,
                &emit,
            ),
            LoginTransport::Pty => self.run_pty(
                &job,
                &program,
                &cmd_spec.args,
                &cmd_spec.env_set,
                &cmd_spec.env_unset,
                &emit,
            ),
        };

        // Ignore post-cancel completion races cleanly.
        if !job.state.lock().unwrap().running {
            return;
        }

        match res {
            Ok(()) => match self.finalize_success(&job, label.as_deref()) {
                Ok((view, host_switched)) => {
                    let acc_id = view.id.clone();
                    let updated = {
                        let mut st = job.state.lock().unwrap();
                        st.running = false;
                        st.ok = Some(true);
                        st.needs_input = false;
                        st.error = None;
                        st.error_detail = None;
                        st.account_id = Some(acc_id.clone());
                        st.clone()
                    };
                    emit(updated);
                    on_changed(&job.agent, Some(acc_id), host_switched);
                }
                Err(err) => {
                    self.restore_on_abort(&job);
                    let updated = {
                        let mut st = job.state.lock().unwrap();
                        st.running = false;
                        st.ok = Some(false);
                        st.needs_input = false;
                        st.error = Some(err.to_string());
                        st.error_detail = err_detail(&err);
                        st.clone()
                    };
                    emit(updated);
                }
            },
            Err(err) => {
                self.restore_on_abort(&job);
                let updated = {
                    let mut st = job.state.lock().unwrap();
                    if st.running {
                        st.running = false;
                        st.ok = Some(false);
                        st.needs_input = false;
                        st.error = Some(err.to_string());
                        st.error_detail = err_detail(&err);
                    }
                    st.clone()
                };
                emit(updated);
            }
        }
    }

    fn finalize_success(
        &self,
        job: &LoginJob,
        label: Option<&str>,
    ) -> Result<(AccountProfileView, bool)> {
        let Some(driver) = job.agent_ref.accounts() else {
            bail!(crate::accounts::err_tool_unsupported());
        };
        let isolation = driver.effective_isolation(AccountAuthKind::Oauth);
        if isolation == AccountIsolation::Isolated {
            let dir = job.staging_dir.as_ref().ok_or_else(|| {
                AppError::i18n(
                    "account.missingCredentialsDir",
                    "Missing account credentials directory",
                )
            })?;
            if !driver.has_isolated_login_credentials(dir) {
                bail!(AppError::i18n(
                    "account.loginNoCredentialsFile",
                    "Login process exited without creating a credentials file",
                ));
            }
            let target_id = job
                .target_account_id
                .as_deref()
                .unwrap_or(job.staging_id.as_str());
            let view = self.accounts.save_oauth_from_dir(
                &job.agent,
                Some(target_id),
                label,
                Some(dir),
                None,
                false,
            )?;
            Ok((view, false))
        } else {
            let home = job.login_home.as_ref().ok_or_else(|| {
                AppError::i18n("account.missingLoginDir", "Missing login staging directory")
            })?;
            let snap = self.accounts.take_snapshot_in_home(&job.agent, home);
            if let Ok(snap) = &snap {
                driver.on_snapshot_captured(&self.accounts, snap, Some(home));
            }
            // Put the host's keyring back first, whatever happens next.
            self.restore_host_keyring(job);
            let url = job.state.lock().unwrap().url.clone();
            remove_login_home(home, &job.spawned, url.as_deref());
            let snap = snap?;
            if snap.is_empty() {
                bail!(AppError::i18n(
                    "account.loginNoNewCredentials",
                    "Login process exited, but no new login credentials were found",
                ));
            }
            driver.validate_login_snapshot(&snap)?;
            // Signing in again to the host's current account refreshes the host too; any other account is only saved.
            let refresh_host = job
                .target_account_id
                .as_deref()
                .is_some_and(|id| self.accounts.active_account_id(&job.agent).as_deref() == Some(id));
            let host_snap = refresh_host.then(|| snap.clone());
            let view = self.accounts.save_oauth_from_dir(
                &job.agent,
                job.target_account_id.as_deref(),
                label,
                None,
                Some(snap),
                false,
            )?;
            if let Some(snap) = host_snap {
                self.accounts.restore_host_snapshot(&job.agent, &snap)?;
            }
            Ok((view, refresh_host))
        }
    }

    fn restore_host_keyring(&self, job: &LoginJob) {
        if let Some(entries) = job.keyring_backup.lock().unwrap().take() {
            self.accounts.bump_host_epoch(&job.agent);
            if let Some(spec) = job.agent_ref.accounts().and_then(|d| d.keyring_spec()) {
                let _ = crate::keyring::restore(spec, &entries);
            }
            self.accounts.bump_host_epoch(&job.agent);
        }
    }

    /// A sign-in of `agent` is running: for a host-active agent its CLI may be writing the host's credentials.
    pub fn login_running(&self, agent: &AgentId) -> bool {
        self.jobs
            .lock()
            .unwrap()
            .values()
            .any(|j| j.agent == *agent && j.state.lock().unwrap().running)
    }

    fn resolve_env(
        &self,
        job: &LoginJob,
        extra_sets: &[(String, String)],
        extra_unsets: &[String],
    ) -> (Vec<(String, String)>, Vec<String>) {
        let mut sets: Vec<(String, String)> = Vec::new();
        let mut unsets: Vec<String> = Vec::new();
        if let Some(home) = &job.login_home {
            let h = |sub: &str| home.join(sub).display().to_string();
            sets.push(("HOME".into(), home.display().to_string()));
            sets.push(("USERPROFILE".into(), home.display().to_string()));
            sets.push(("APPDATA".into(), h("AppData/Roaming")));
            sets.push(("LOCALAPPDATA".into(), h("AppData/Local")));
            sets.push(("XDG_DATA_HOME".into(), h(".local/share")));
            sets.push(("XDG_CONFIG_HOME".into(), h(".config")));
            unsets.extend(["HOMEDRIVE".into(), "HOMEPATH".into()]);
        }
        sets.extend(extra_sets.iter().cloned());
        unsets.extend(extra_unsets.iter().cloned());
        (sets, unsets)
    }

    fn run_piped(
        &self,
        job: &Arc<LoginJob>,
        program: &PathBuf,
        args: &[String],
        extra_sets: &[(String, String)],
        extra_unsets: &[String],
        emit: &LoginEmitFn,
    ) -> Result<()> {
        let mut cmd = crate::adapters::std_command(program, args);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }
        let (sets, unsets) = self.resolve_env(job, extra_sets, extra_unsets);
        for (k, v) in sets {
            cmd.env(k, v);
        }
        for k in unsets {
            cmd.env_remove(k);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            unsafe {
                cmd.pre_exec(|| {
                    libc::setpgid(0, 0);
                    Ok(())
                });
            }
        }
        if !job.state.lock().unwrap().running {
            return Ok(());
        }
        let mut child = cmd.spawn()?;
        watch_spawned(job, Some(child.id()));
        #[cfg(unix)]
        let pid = child.id();

        let (tx, rx) = mpsc::channel::<String>();
        let stdin = child.stdin.take();
        if let Some(mut sin) = stdin {
            std::thread::spawn(move || {
                while let Ok(line) = rx.recv() {
                    let trimmed = line.trim_end_matches(['\r', '\n']);
                    if sin.write_all(trimmed.as_bytes()).is_err()
                        || sin.write_all(b"\n").is_err()
                        || sin.flush().is_err()
                    {
                        break;
                    }
                }
            });
        }

        let child_arc: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(None));
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        *child_arc.lock().unwrap() = Some(child);

        {
            let mut h = job.handles.lock().unwrap();
            h.stdin_tx = Some(tx);
            let ca = child_arc.clone();
            h.cancel_fn = Some(Box::new(move || {
                #[cfg(unix)]
                unsafe {
                    libc::killpg(pid as i32, libc::SIGKILL);
                }
                if let Some(ref mut c) = *ca.lock().unwrap() {
                    let _ = c.kill();
                }
            }));
        }
        // Re-check after installing cancel_fn in case cancel() arrived during spawn.
        if !job.state.lock().unwrap().running {
            if let Some(f) = job.handles.lock().unwrap().cancel_fn.take() {
                f();
            }
            if let Some(ref mut c) = *child_arc.lock().unwrap() {
                let _ = c.wait();
            }
            return Ok(());
        }

        let t1 = stdout.map(|r| {
            let j = job.clone();
            let e = emit.clone();
            std::thread::spawn(move || read_stream_chunks(r, &j, &e, None))
        });
        let t2 = stderr.map(|r| {
            let j = job.clone();
            let e = emit.clone();
            std::thread::spawn(move || read_stream_chunks(r, &j, &e, None))
        });

        let status: Result<std::process::ExitStatus> = loop {
            let poll = {
                let mut g = child_arc.lock().unwrap();
                match g.as_mut() {
                    Some(c) => c.try_wait(),
                    None => {
                        break Err(AppError::i18n(
                            "account.loginProcessTerminated",
                            "Login process terminated",
                        )
                        .into())
                    }
                }
            };
            match poll {
                Ok(Some(st)) => break Ok(st),
                Ok(None) => std::thread::sleep(std::time::Duration::from_millis(80)),
                Err(e) => break Err(e.into()),
            }
        };

        if let Some(t) = t1 {
            let _ = t.join();
        }
        if let Some(t) = t2 {
            let _ = t.join();
        }

        let st = status?;
        if !st.success() {
            if let Some(hint) = job.state.lock().unwrap().output.last().cloned() {
                bail!("{hint}");
            }
            let code = st.code().unwrap_or(-1);
            bail!(AppError::i18n(
                "account.loginCommandFailed",
                format!("Login command exited with code {code}"),
            )
            .param("code", code));
        }
        Ok(())
    }

    fn run_pty(
        &self,
        job: &Arc<LoginJob>,
        program: &PathBuf,
        args: &[String],
        extra_sets: &[(String, String)],
        extra_unsets: &[String],
        emit: &LoginEmitFn,
    ) -> Result<()> {
        let pty = native_pty_system();
        let pair = pty.openpty(PtySize {
            rows: 30,
            // Wide enough that ConPTY doesn't wrap long authorization URLs across lines.
            cols: 2000,
            pixel_width: 0,
            pixel_height: 0,
        })?;
        let is_script = program
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"))
            .unwrap_or(false);
        let mut cmd = if cfg!(windows) && is_script {
            let mut c = CommandBuilder::new("cmd");
            c.arg("/c");
            c.arg(program);
            c
        } else {
            CommandBuilder::new(program)
        };
        for a in args {
            cmd.arg(a);
        }
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        let (sets, unsets) = self.resolve_env(job, extra_sets, extra_unsets);
        for (k, v) in sets {
            cmd.env(k, v);
        }
        for k in unsets {
            cmd.env_remove(k);
        }
        if !job.state.lock().unwrap().running {
            return Ok(());
        }
        let mut child = pair.slave.spawn_command(cmd)?;
        drop(pair.slave);
        watch_spawned(job, child.process_id());

        let reader = pair.master.try_clone_reader()?;
        let writer: Arc<Mutex<Box<dyn Write + Send>>> =
            Arc::new(Mutex::new(pair.master.take_writer()?));
        let (tx, rx) = mpsc::channel::<String>();
        let w_in = writer.clone();
        std::thread::spawn(move || {
            while let Ok(line) = rx.recv() {
                let mut w = w_in.lock().unwrap();
                if w.write_all(line.as_bytes()).is_err()
                    || w.write_all(b"\r").is_err()
                    || w.flush().is_err()
                {
                    break;
                }
            }
        });

        let killer = Arc::new(Mutex::new(Some(child.clone_killer())));
        {
            let mut h = job.handles.lock().unwrap();
            h.stdin_tx = Some(tx);
            h.pty_master = Some(pair.master);
            let k = killer.clone();
            h.cancel_fn = Some(Box::new(move || {
                if let Some(mut kill) = k.lock().unwrap().take() {
                    let _ = kill.kill();
                }
            }));
        }
        // Re-check after installing cancel_fn so a cancel() racing with spawn cannot leak an orphan PTY process.
        if !job.state.lock().unwrap().running {
            if let Some(f) = job.handles.lock().unwrap().cancel_fn.take() {
                f();
            }
            drop(job.handles.lock().unwrap().pty_master.take());
            let _ = child.wait();
            return Ok(());
        }

        let j_r = job.clone();
        let e_r = emit.clone();
        // Windows ConPTY starts by asking for the cursor position (ESC[6n) and the child prints nothing until
        // someone answers; a real terminal (xterm.js) does that, here we answer "row 1, column 1".
        let w_q = writer.clone();
        let answer: Box<dyn Fn() + Send> = Box::new(move || {
            let mut w = w_q.lock().unwrap();
            let _ = w.write_all(b"\x1b[1;1R");
            let _ = w.flush();
        });
        let t = std::thread::spawn(move || read_stream_chunks(reader, &j_r, &e_r, Some(answer)));

        let status = child.wait()?;
        drop(job.handles.lock().unwrap().pty_master.take());
        let _ = t.join();
        if !status.success() {
            if let Some(hint) = extract_pty_failure_hint(&job.state.lock().unwrap()) {
                bail!("{hint}");
            }
            let code = status.exit_code();
            bail!(AppError::i18n(
                "account.loginCommandFailed",
                format!("Login command exited with code {code}"),
            )
            .param("code", code));
        }
        Ok(())
    }
}

fn read_stream_chunks<R: Read>(
    mut reader: R,
    job: &LoginJob,
    emit: &LoginEmitFn,
    on_cursor_query: Option<Box<dyn Fn() + Send>>,
) {
    let mut buf = [0u8; 2048];
    let mut pending = String::new();
    loop {
        match reader.read(&mut buf) {
            Ok(0) => {
                if !pending.trim().is_empty() {
                    ingest_line(job, &pending, emit);
                }
                break;
            }
            Ok(n) => {
                let chunk = String::from_utf8_lossy(&buf[..n]);
                if let Some(answer) = &on_cursor_query {
                    for _ in 0..chunk.matches("\x1b[6n").count() {
                        answer();
                    }
                }
                pending.push_str(&chunk);
                while let Some(pos) = pending.find('\n') {
                    let line = pending[..pos].to_string();
                    pending.drain(..=pos);
                    ingest_line(job, &line, emit);
                }
                // Flush prompt lines that wait for inline stdin without a trailing newline.
                // Strip trailing VT/ANSI sequences (e.g. Windows ConPTY `\x1b[?25h`) first so prompts flush reliably.
                let clean_pending = strip_ansi(&pending);
                let trimmed = clean_pending.trim_end();
                if trimmed.ends_with(':') || trimmed.ends_with('?') {
                    let line = std::mem::take(&mut pending);
                    ingest_line(job, &line, emit);
                }
            }
            Err(_) => break,
        }
    }
}

fn extract_pty_failure_hint(st: &AccountLoginUpdate) -> Option<String> {
    if let Some(err) = st
        .input_error
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(err.to_string());
    }
    let is_clack_chrome = |s: &str| {
        let low = s.to_ascii_lowercase();
        s.is_empty()
            || matches!(
                low.as_str(),
                "failed"
                    | "cancelled"
                    | "canceled"
                    | "connect an integration"
                    | "authorization started"
                    | "waiting for authorization..."
            )
    };
    for line in st.output.iter().rev() {
        let stripped = line
            .trim_start_matches(|c: char| {
                matches!(c, '│' | '└' | '┌' | '◇' | '◆' | '●' | '■' | '─' | ' ')
            })
            .trim();
        if !is_clack_chrome(stripped) {
            return Some(stripped.to_string());
        }
    }
    st.output.last().cloned()
}

fn ingest_line(job: &LoginJob, raw_line: &str, emit: &LoginEmitFn) {
    let clean = strip_ansi(raw_line).trim().to_string();
    if clean.is_empty() {
        return;
    }
    // Skip interactive TUI keystroke cursor redraw echo lines (e.g. Clack `│  h█│  ht█...`)
    // so pasted OAuth callback URLs/codes are neither spammed nor leaked in raw logs.
    if clean.contains('█') {
        return;
    }
    let low = clean.to_ascii_lowercase();

    // Check one-shot automatic PTY prompt answers outside of job.state lock to avoid lock-ordering hazards.
    let auto_reply = {
        let mut q = job.auto_answers.lock().unwrap();
        q.iter()
            .position(|(needle, _)| low.contains(needle.as_str()))
            .map(|idx| q.remove(idx).1)
    };
    let did_auto_reply = auto_reply.is_some();
    if let Some(reply) = auto_reply {
        if !reply.trim().is_empty() {
            job.auto_sent_echoes
                .lock()
                .unwrap()
                .push(reply.trim().to_string());
        }
        if let Some(tx) = job.handles.lock().unwrap().stdin_tx.clone() {
            let _ = tx.send(reply);
        }
    }

    // Snapshot submitted inputs and auto-sent replies outside job.state lock.
    let submitted: Vec<String> = job.submitted_inputs.lock().unwrap().clone();
    let is_submitted_secret_echo = submitted.iter().any(|s| matches_echoed_input(&clean, s));
    let is_auto_reply_echo = {
        let echoes = job.auto_sent_echoes.lock().unwrap();
        echoes.iter().any(|e| matches_echoed_input(&clean, e))
    };

    let updated = {
        let mut st = job.state.lock().unwrap();
        // Avoid logging echoed local callback URLs or pasted authorization codes (e.g. `code#state`).
        let is_pasted_secret_echo = extract_url(&clean)
            .is_some_and(|u| is_local_url(&u) && (u.contains("code=") || u.contains("state=")));
        let is_secret_echo = is_pasted_secret_echo || is_submitted_secret_echo;
        if !is_secret_echo {
            if st.output.len() >= 100 {
                st.output.remove(0);
            }
            st.output.push(redact_submitted_secrets(&clean, &submitted));
        }
        // Extract first non-local sign-in URL (skipping echoed submitted/auto-answered values),
        // and allow upgrading it to a more specific URL on the same endpoint or origin.
        if !is_secret_echo && !is_auto_reply_echo {
            if let Some(u) = extract_url(&clean).filter(|u| !is_local_url(u)) {
                let should_set = match st.url.as_deref() {
                    None => true,
                    Some(existing) => {
                        u.len() > existing.len()
                            && u.starts_with(existing)
                            && matches!(u.as_bytes().get(existing.len()), Some(b'?' | b'/'))
                    }
                };
                if should_set {
                    st.url = Some(u);
                }
            }
        }
        if st.expires_at.is_none() {
            if let Some(mins) = expiry_minutes(&clean) {
                st.expires_at = Some(crate::util::now_ms() + mins as i64 * 60_000);
            }
        }
        let is_device_hint_text = |s: &str| {
            let l = s.to_ascii_lowercase();
            l.contains("enter code") || l.contains("paste the url") || l.contains("paste this url")
        };
        if !is_secret_echo {
            if let Some(c) = extract_device_code(&clean) {
                let first_code = st.code.is_none();
                st.code = Some(c);
                // If an earlier browser-device hint line arrived before the code line, clear the
                // stale manual-input flag so the UI shows the device-code flow instead of a paste box.
                if first_code
                    && st.needs_input
                    && st.prompt.as_deref().is_some_and(is_device_hint_text)
                {
                    st.needs_input = false;
                    st.prompt = None;
                }
            }
        }

        let provider_action = job
            .agent_ref
            .provider_auth()
            .map(|pa| pa.inspect_login_line(&clean, &low, st.code.is_some()));
        if let Some(err) = provider_action.as_ref().and_then(|a| a.input_error.clone()) {
            st.input_error = Some(redact_submitted_secrets(&err, &submitted));
        }
        let is_browser_device_hint = st.code.is_some() && is_device_hint_text(&low);
        let needs_manual_input = if did_auto_reply || is_secret_echo || is_browser_device_hint {
            false
        } else if let Some(action) = provider_action {
            action.needs_manual_input.unwrap_or(false)
        } else if st.provider_id.is_none() {
            low.contains("paste")
                || low.contains("enter code")
                || low.contains("authorization code")
                || low.contains("press enter")
        } else {
            false
        };
        if needs_manual_input {
            st.needs_input = true;
            st.prompt = Some(clean);
        }
        st.clone()
    };
    emit(updated);
}

/// Detect whether a PTY line is an echo of a previously submitted or auto-answered value.
/// Requires either a full-line match (ignoring Clack `│` rail prefix) or a suffix directly
/// following an explicit prompt/border delimiter (`:`, `?`, `>`, `│`), never an arbitrary space.
fn matches_echoed_input(clean: &str, needle: &str) -> bool {
    if needle.is_empty() || clean.starts_with(['◆', '■']) {
        return false;
    }
    let stripped = clean.trim_start_matches(['│', ' ']).trim();
    if stripped == needle {
        return true;
    }
    clean.strip_suffix(needle).is_some_and(|prefix| {
        let p = prefix.trim_end_matches(' ');
        p.ends_with(':') || p.ends_with('?') || p.ends_with('>') || p.ends_with('│')
    })
}

fn is_token_like_secret(s: &str) -> bool {
    if s.chars().any(char::is_whitespace) {
        return false;
    }
    s.len() >= 16
        || (s.len() >= 6 && !s.chars().all(|c| c.is_ascii_alphabetic()))
        || s.contains('#')
}

/// Mask any previously submitted token-like value embedded inside an error or status log line
/// without dropping the line, interfering with prompt detection, or garbling ordinary English prose.
fn redact_submitted_secrets(line: &str, submitted: &[String]) -> String {
    let mut out = line.to_string();
    for s in submitted {
        if is_token_like_secret(s) && out.contains(s.as_str()) {
            out = out.replace(s.as_str(), "[redacted]");
        }
    }
    out
}

fn strip_ansi(s: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\r").unwrap()
    });
    re.replace_all(s, "").into_owned()
}

fn extract_url(line: &str) -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"https?://[^\s<>]+").unwrap());
    let m = re.find(line)?;
    Some(m.as_str().trim_end_matches([',', '.', ')', ']']).to_string())
}

/// Delete a sign-in's staging home. On Windows the CLI may have opened the browser from it (with USERPROFILE pointing
/// there, Chrome / Edge make a fresh profile inside it), and those processes keep files open: end them first.
fn remove_login_home(home: &std::path::Path, spawned: &Mutex<Vec<u32>>, url: Option<&str>) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        for pid in std::mem::take(&mut *spawned.lock().unwrap()) {
            let _ = Command::new("taskkill")
                .args(["/F", "/T", "/PID", &pid.to_string()])
                .creation_flags(0x0800_0000)
                .output();
        }
        const PS_KILL_SCRIPT: &str = r#"$h = $env:YI_LOGIN_HOME; $u = $env:YI_LOGIN_URL; Get-CimInstance Win32_Process | Where-Object { $_.ProcessId -ne $PID -and $_.CommandLine -and (($h -and $_.CommandLine.Contains($h)) -or ($u -and $_.CommandLine.Contains($u))) } | ForEach-Object { taskkill /F /T /PID $_.ProcessId 2>&1 | Out-Null }"#;
        let _ = Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", PS_KILL_SCRIPT])
            .env("YI_LOGIN_HOME", home.as_os_str())
            .env("YI_LOGIN_URL", url.unwrap_or(""))
            .creation_flags(0x0800_0000)
            .output();
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    #[cfg(not(windows))]
    {
        let _ = url;
        drop(spawned.lock().unwrap().drain(..));
    }
    for _ in 0..10 {
        if std::fs::remove_dir_all(home).is_ok() || !home.exists() {
            break;
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            let _ = Command::new("cmd")
                .arg("/c")
                .arg("rmdir")
                .arg("/s")
                .arg("/q")
                .arg(home)
                .creation_flags(0x0800_0000)
                .output();
            if !home.exists() {
                break;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
}

/// Windows, sign-ins in a staging home: note every process below the CLI while it runs.
fn watch_spawned(job: &Arc<LoginJob>, cli_pid: Option<u32>) {
    if !cfg!(windows) || job.login_home.is_none() {
        return;
    }
    let Some(root) = cli_pid else { return };
    let job = job.clone();
    std::thread::spawn(move || {
        while job.state.lock().unwrap().running {
            let found = crate::proctree::descendants(root);
            let mut g = job.spawned.lock().unwrap();
            for pid in found {
                if !g.contains(&pid) {
                    g.push(pid);
                }
            }
            drop(g);
            std::thread::sleep(std::time::Duration::from_millis(700));
        }
    });
}

fn is_local_url(u: &str) -> bool {
    let rest = u.split_once("://").map(|(_, r)| r).unwrap_or(u);
    rest.starts_with("localhost") || rest.starts_with("127.0.0.1") || rest.starts_with("[::1]")
}

/// "expires in 15 minutes" -> 15
fn expiry_minutes(line: &str) -> Option<u64> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"(?i)expires?\s+in\s+(\d{1,3})\s*(?:minutes?|mins?)\b").unwrap());
    re.captures(line)?[1].parse().ok()
}

fn extract_device_code(line: &str) -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"\b([A-Z0-9]{4,5}-[A-Z0-9]{4,6})\b").unwrap());
    static URL_RE: OnceLock<Regex> = OnceLock::new();
    let url_re = URL_RE.get_or_init(|| Regex::new(r"https?://\S+").unwrap());
    for u in url_re.find_iter(line) {
        if let Some(c) = u.as_str().split("user_code=").nth(1) {
            let c: String = c
                .chars()
                .take_while(|ch| ch.is_ascii_alphanumeric() || *ch == '-')
                .collect();
            if re.is_match(&c) {
                return Some(c);
            }
        }
    }
    let line = url_re.replace_all(line, " ");
    for cap in re.captures_iter(&line) {
        let token = &cap[1];
        if token.bytes().any(|b| b.is_ascii_uppercase()) {
            return Some(token.to_string());
        }
    }
    static ENTER_CODE_RE: OnceLock<Regex> = OnceLock::new();
    let enter_re = ENTER_CODE_RE.get_or_init(|| {
        Regex::new(r"(?i)\benter\s+code\s*:\s*([A-Za-z0-9][A-Za-z0-9_-]{3,31})\b").unwrap()
    });
    if let Some(cap) = enter_re.captures(&line) {
        return Some(cap[1].to_string());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use yi_proto::{ToolKind};

    fn test_registry() -> Arc<AgentRegistry> {
        Arc::new(AgentRegistry::new(false))
    }

    #[test]
    fn account_login_core_contains_zero_concrete_agent_branches() {
        let src = include_str!("account_login.rs").replace("\r\n", "\n");
        let (prod, _) = src
            .split_once("\n#[cfg(test)]\nmod tests")
            .expect("account_login.rs has #[cfg(test)] mod tests");
        assert!(
            prod.lines().count() > 1300,
            "account_login.rs guard must cover full production code"
        );
        crate::agents::arch_guards::assert_zero_concrete_agents(
            "account_login.rs",
            prod,
            &[
                "ToolKind::",
                "agent_ids::",
                "CODEX_HOME",
                "CLAUDE_CONFIG_DIR",
                "QODER_CONFIG_DIR",
                "CURSOR_API_KEY",
                "CURSOR_CONFIG_DIR",
                "GEMINI_API_KEY",
                "github-copilot",
                "gitlab",
            ],
            &["on_cursor_query"],
        );
    }

    #[test]
    fn extracts_codex_device_url_and_code() {
        let sample = "\x1b[32m  1. Open this link in your browser:\x1b[0m\n     https://auth.openai.com/codex/device\n  2. Enter this one-time code:\n     W4K9-P2X8M\n";
        let mut url = None;
        let mut code = None;
        for line in sample.lines() {
            let clean = strip_ansi(line).trim().to_string();
            if url.is_none() {
                url = extract_url(&clean);
            }
            if code.is_none() {
                code = extract_device_code(&clean);
            }
        }
        assert_eq!(url.as_deref(), Some("https://auth.openai.com/codex/device"));
        assert_eq!(code.as_deref(), Some("W4K9-P2X8M"));
        // Plain dates must not be misidentified as device codes.
        assert_eq!(extract_device_code("2026-1115"), None);
        assert_eq!(
            extract_device_code("Code: MJCG-RMTNOpen this URL: https://view.awsapps.com/start/#/device?user_code=MJCG-RMTN").as_deref(),
            Some("MJCG-RMTN")
        );
        assert_eq!(
            extract_device_code("https://auth.openai.com/codex/device?x=ABCD-EFGH1"),
            None
        );
        assert_eq!(
            expiry_minutes("2. Enter this one-time code (expires in 15 minutes)"),
            Some(15)
        );
        assert!(is_local_url("http://localhost:1455"));
        assert!(!is_local_url("https://auth.openai.com/oauth/authorize?x=1"));
    }

    #[test]
    fn extracts_agy_google_oauth_url() {
        let line = "  https://accounts.google.com/o/oauth2/auth?client_id=123&redirect_uri=https%3A%2F%2Fantigravity.google%2Foauth-callback";
        assert_eq!(
            extract_url(line).as_deref(),
            Some("https://accounts.google.com/o/oauth2/auth?client_id=123&redirect_uri=https%3A%2F%2Fantigravity.google%2Foauth-callback")
        );
    }

    fn make_provider_job(
        reg: &AgentRegistry,
        agent: AgentId,
        pid: &str,
        mode: &str,
        auto_answers: Vec<(String, String)>,
        stdin_tx: Option<mpsc::Sender<String>>,
    ) -> LoginJob {
        let agent_ref = reg.builtin(&agent).unwrap().clone();
        let init = AccountLoginUpdate {
            job_id: format!("{}-{pid}", agent.as_str()),
            agent: Some(agent.clone()),
            tool: agent.legacy_tool_fallback(),
            account_id: None,
            mode: mode.into(),
            running: true,
            ok: None,
            url: None,
            code: None,
            prompt: None,
            input_error: None,
            needs_input: false,
            output: Vec::new(),
            error: None,
            error_detail: None,
            expires_at: None,
            provider_id: Some(pid.into()),
        };
        LoginJob {
            agent,
            agent_ref,
            target_account_id: None,
            staging_id: format!("{pid}-job"),
            staging_dir: None,
            cleanup_dir_on_abort: false,
            login_home: None,
            keyring_backup: Mutex::new(None),
            spawned: Arc::new(Mutex::new(Vec::new())),
            auto_answers: Mutex::new(auto_answers),
            auto_sent_echoes: Mutex::new(Vec::new()),
            submitted_inputs: Mutex::new(Vec::new()),
            state: Mutex::new(init),
            handles: Mutex::new(RunningHandles {
                cancel_fn: None,
                stdin_tx,
                pty_master: None,
            }),
        }
    }

    #[test]
    fn extracts_opencode_device_code_without_requesting_stdin_input() {
        let reg = test_registry();
        let sample = concat!(
            "┌  Connect an integration\n",
            "●  Enter code: SPFD-TSHH\n",
            "●  https://opencode.ai/console/device?user_code=SPFD-TSHH&client_id=opencode-cli\n",
            "◇  Waiting for authorization...\n",
        );
        let job = make_provider_job(
            &reg,
            AgentId::builtin("opencode"),
            "opencode",
            "device",
            vec![],
            None,
        );
        let emit: LoginEmitFn = Arc::new(|_| {});
        for line in sample.lines() {
            ingest_line(&job, line, &emit);
        }
        let st = job.state.lock().unwrap();
        assert_eq!(st.code.as_deref(), Some("SPFD-TSHH"));
        assert_eq!(
            st.url.as_deref(),
            Some("https://opencode.ai/console/device?user_code=SPFD-TSHH&client_id=opencode-cli")
        );
        assert!(!st.needs_input, "OpenCode device flow must not prompt for stdin");
        assert_eq!(st.tool, ToolKind::Opencode);
    }

    #[test]
    fn extracts_pi_device_code_and_browser_paste_flows() {
        let reg = test_registry();
        let pi = AgentId::builtin("pi");
        let emit: LoginEmitFn = Arc::new(|_| {});

        // 1. Device code flow (openai-codex): extracts URL & code, must NOT prompt for stdin.
        let codex_job = make_provider_job(&reg, pi.clone(), "openai-codex", "no-browser", vec![], None);
        for line in [
            "Select OpenAI Codex login method: Device code login (headless)",
            "Open https://auth.openai.com/codex/device and enter code: W0BF-SFIYS",
            "Waiting for authentication...",
        ] {
            ingest_line(&codex_job, line, &emit);
        }
        {
            let st = codex_job.state.lock().unwrap();
            assert_eq!(st.url.as_deref(), Some("https://auth.openai.com/codex/device"));
            assert_eq!(st.code.as_deref(), Some("W0BF-SFIYS"));
            assert!(!st.needs_input, "Pi device code flow must not request stdin");
        }

        // 2. Browser + paste redirect URL flow (openai / google-ai-ultra): extracts URL and enables paste input.
        let oai_job = make_provider_job(&reg, pi.clone(), "openai", "no-browser", vec![], None);
        for line in [
            "Open this URL to sign in:",
            "  https://auth.openai.com/api/accounts/authorize?client_id=dynamic_agent_client&state=abc",
            "Complete login in your browser, or paste the final redirect URL here: (http://127.0.0.1:1455/auth/callback):",
        ] {
            ingest_line(&oai_job, line, &emit);
        }
        {
            let st = oai_job.state.lock().unwrap();
            assert_eq!(
                st.url.as_deref(),
                Some("https://auth.openai.com/api/accounts/authorize?client_id=dynamic_agent_client&state=abc")
            );
            assert!(st.code.is_none());
            assert!(st.needs_input, "Pi browser-paste flow should request callback URL input");
        }

        // 3. Non-standard Pi device code (numeric/lowercase, no hyphen): extracted and must NOT trigger paste input.
        let num_job = make_provider_job(&reg, pi.clone(), "custom-device", "no-browser", vec![], None);
        ingest_line(
            &num_job,
            "Open https://example.com/device and enter code: 12345678",
            &emit,
        );
        {
            let st = num_job.state.lock().unwrap();
            assert_eq!(st.url.as_deref(), Some("https://example.com/device"));
            assert_eq!(st.code.as_deref(), Some("12345678"));
            assert!(!st.needs_input, "Pi device code notice must never trigger stdin paste box");
        }

        // 4. Inline google-ai-ultra prompt with trailing Windows ConPTY ANSI sequence (no trailing newline)
        // must flush BEFORE EOF (while the child process is still blocked waiting for stdin).
        struct OneChunkThenAssert<'a> {
            data: Option<&'a [u8]>,
            job: &'a LoginJob,
            flushed_before_eof: &'a std::sync::atomic::AtomicBool,
        }
        impl Read for OneChunkThenAssert<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if let Some(d) = self.data.take() {
                    let n = d.len().min(buf.len());
                    buf[..n].copy_from_slice(&d[..n]);
                    Ok(n)
                } else {
                    if self.job.state.lock().unwrap().needs_input {
                        self.flushed_before_eof
                            .store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                    Ok(0)
                }
            }
        }
        let google_job = make_provider_job(&reg, pi, "google-ai-ultra", "no-browser", vec![], None);
        let flushed_before_eof = std::sync::atomic::AtomicBool::new(false);
        let stream = concat!(
            "Open this URL to sign in:\n",
            "  https://accounts.google.com/o/oauth2/v2/auth?client_id=test\n",
            "Continue with Google in your browser. If the browser is on another machine, paste the final URL from its address bar here: (http://127.0.0.1:37481/oauth2callback): \x1b[?25h"
        );
        let reader = OneChunkThenAssert {
            data: Some(stream.as_bytes()),
            job: &google_job,
            flushed_before_eof: &flushed_before_eof,
        };
        read_stream_chunks(reader, &google_job, &emit, None);
        assert!(
            flushed_before_eof.load(std::sync::atomic::Ordering::SeqCst),
            "Trailing ConPTY ANSI sequence must flush inline prompt BEFORE EOF"
        );
        {
            let st = google_job.state.lock().unwrap();
            assert_eq!(
                st.url.as_deref(),
                Some("https://accounts.google.com/o/oauth2/v2/auth?client_id=test")
            );
            assert!(st.code.is_none());
            assert!(st.needs_input);
        }
    }

    #[test]
    fn provider_login_handles_copilot_anthropic_openrouter_xai_and_opencode_clack_paste() {
        let reg = test_registry();
        let oc = AgentId::builtin("opencode");
        let pi = AgentId::builtin("pi");
        let oc_pa = reg.builtin(&oc).unwrap().provider_auth().unwrap();
        let pi_pa = reg.builtin(&pi).unwrap().provider_auth().unwrap();
        let emit: LoginEmitFn = Arc::new(|_| {});

        // 1. OpenCode --answer args for GitHub Copilot (default github.com vs Enterprise) and GitLab.
        let empty = BTreeMap::new();
        assert_eq!(
            oc_pa.prepare_login("github-copilot", "device", &empty).unwrap().args,
            vec![
                "auth",
                "login",
                "github-copilot",
                "--method",
                "device",
                "--answer",
                "deploymentType=github.com",
            ]
        );
        let mut ent = BTreeMap::new();
        ent.insert("enterpriseUrl".into(), "company.ghe.com".into());
        assert_eq!(
            oc_pa.prepare_login("github-copilot", "device", &ent).unwrap().args,
            vec![
                "auth",
                "login",
                "github-copilot",
                "--method",
                "device",
                "--answer",
                "deploymentType=enterprise",
                "--answer",
                "enterpriseUrl=company.ghe.com",
            ]
        );
        assert_eq!(
            oc_pa.prepare_login("gitlab", "pkce", &empty).unwrap().args,
            vec![
                "auth",
                "login",
                "gitlab",
                "--method",
                "pkce",
                "--answer",
                "instanceUrl=https://gitlab.com",
            ]
        );

        // 2. Pi GitHub Copilot normalizes full https:// Enterprise URL to bare domain,
        //    auto-answers once, ignores echoed domain/URL, and locks onto /login/device.
        let mut ent_https = BTreeMap::new();
        ent_https.insert("enterpriseUrl".into(), "https://company.ghe.com/".into());
        let pi_launch = pi_pa.prepare_login("github-copilot", "no-browser", &ent_https).unwrap();
        let (tx, rx) = mpsc::channel::<String>();
        let pi_copilot = make_provider_job(
            &reg,
            pi.clone(),
            "github-copilot",
            "no-browser",
            pi_launch.auto_answers,
            Some(tx),
        );
        ingest_line(
            &pi_copilot,
            "GitHub Enterprise URL/domain (blank for github.com) (company.ghe.com):",
            &emit,
        );
        assert_eq!(rx.try_recv().ok().as_deref(), Some("company.ghe.com"));
        ingest_line(
            &pi_copilot,
            "GitHub Enterprise URL/domain (blank for github.com) (company.ghe.com):",
            &emit,
        );
        assert!(rx.try_recv().is_err());
        ingest_line(&pi_copilot, "https://company.ghe.com", &emit);
        ingest_line(
            &pi_copilot,
            "Open https://company.ghe.com/login/device and enter code: CB4C-990C",
            &emit,
        );
        {
            let st = pi_copilot.state.lock().unwrap();
            assert_eq!(st.url.as_deref(), Some("https://company.ghe.com/login/device"));
            assert_eq!(st.code.as_deref(), Some("CB4C-990C"));
            assert!(!st.needs_input);
        }

        // 3. Pi Anthropic (copy-code) and OpenRouter (skip local callback, request paste).
        let pi_ant = make_provider_job(&reg, pi.clone(), "anthropic", "no-browser", vec![], None);
        for line in [
            "Select Anthropic login method: Copy code login (headless)",
            "Open this URL to sign in:",
            "  https://claude.ai/oauth/authorize?code=true&state=xyz",
            "Paste the code Anthropic shows after you sign in: (code#state):",
        ] {
            ingest_line(&pi_ant, line, &emit);
        }
        pi_ant
            .submitted_inputs
            .lock()
            .unwrap()
            .push("secret_ant_code#state_999".into());
        ingest_line(&pi_ant, "secret_ant_code#state_999", &emit);
        ingest_line(
            &pi_ant,
            "Paste the code Anthropic shows after you sign in: secret_ant_code#state_999",
            &emit,
        );
        {
            let st = pi_ant.state.lock().unwrap();
            assert_eq!(
                st.url.as_deref(),
                Some("https://claude.ai/oauth/authorize?code=true&state=xyz")
            );
            assert!(st.code.is_none());
            assert!(st.needs_input);
            assert!(
                st.output.iter().all(|l| !l.contains("secret_ant_code")),
                "non-URL pasted OAuth codes must not leak into output log"
            );
        }

        let pi_or = make_provider_job(&reg, pi, "openrouter", "no-browser", vec![], None);
        for line in [
            "Listening for OpenRouter OAuth callback on http://127.0.0.1:42415/oauth/callback/id",
            "Open this URL to sign in:",
            "  https://openrouter.ai/auth?callback_url=http%3A%2F%2F127.0.0.1%3A42415",
            "Complete sign-in in your browser, or paste the authorization code / redirect URL here:",
        ] {
            ingest_line(&pi_or, line, &emit);
        }
        {
            let st = pi_or.state.lock().unwrap();
            assert_eq!(
                st.url.as_deref(),
                Some("https://openrouter.ai/auth?callback_url=http%3A%2F%2F127.0.0.1%3A42415")
            );
            assert!(st.needs_input);
        }

        // 4. OpenCode xAI device flow upgrades bare device URL to pre-filled ?user_code URL.
        let oc_xai = make_provider_job(&reg, oc.clone(), "xai", "device", vec![], None);
        for line in [
            "●  Open https://accounts.x.ai/oauth2/device on any device and enter code: CF7H-WG3F",
            "●  https://accounts.x.ai/oauth2/device?user_code=CF7H-WG3F",
            "◇  Waiting for authorization...",
        ] {
            ingest_line(&oc_xai, line, &emit);
        }
        {
            let st = oc_xai.state.lock().unwrap();
            assert_eq!(st.code.as_deref(), Some("CF7H-WG3F"));
            assert_eq!(
                st.url.as_deref(),
                Some("https://accounts.x.ai/oauth2/device?user_code=CF7H-WG3F")
            );
            assert!(!st.needs_input);
        }

        // 5. OpenCode Clack browser-paste flow.
        let oc_google = make_provider_job(&reg, oc.clone(), "google-ai-plan", "google", vec![], None);
        for line in [
            "●  Complete Google sign-in in your browser.",
            "●  https://accounts.google.com/o/oauth2/v2/auth?client_id=test",
            "◇  Waiting for authorization...",
            "◆  If the browser can't reach this machine, paste the URL it was redirected to",
        ] {
            ingest_line(&oc_google, line, &emit);
        }
        {
            let st = oc_google.state.lock().unwrap();
            assert_eq!(
                st.url.as_deref(),
                Some("https://accounts.google.com/o/oauth2/v2/auth?client_id=test")
            );
            assert!(st.needs_input);
        }
        {
            let mut st = oc_google.state.lock().unwrap();
            st.needs_input = false;
            st.prompt = None;
            st.input_error = None;
        }
        ingest_line(
            &oc_google,
            "│  h█│  ht█│  http://127.0.0.1:43283/oauth2callback?code=secret█",
            &emit,
        );
        ingest_line(
            &oc_google,
            "◇  If the browser can't reach this machine, paste the URL it was redirected to",
            &emit,
        );
        assert!(
            !oc_google.state.lock().unwrap().needs_input,
            "completed ◇ echo must not re-open paste prompt"
        );
        ingest_line(
            &oc_google,
            "│  http://127.0.0.1:43283/oauth2callback?code=secret&state=bad",
            &emit,
        );
        ingest_line(
            &oc_google,
            "■  Paste the full URL from the browser's address bar",
            &emit,
        );
        ingest_line(
            &oc_google,
            "◆  If the browser can't reach this machine, paste the URL it was redirected to",
            &emit,
        );
        {
            let st = oc_google.state.lock().unwrap();
            assert!(st.needs_input, "re-prompt after error must reopen paste input");
            assert_eq!(
                st.input_error.as_deref(),
                Some("Paste the full URL from the browser's address bar")
            );
            assert!(
                st.output.iter().all(|l| !l.contains("code=secret")),
                "pasted callback secrets must not be stored in raw output log"
            );
        }

        // Submitting common words that appear in prompts or errors must not suppress ◆ / non-◆
        // retry prompts or drop ■ errors, while actual echoes and embedded tokens stay redacted.
        {
            let mut st = oc_google.state.lock().unwrap();
            st.needs_input = false;
            st.prompt = None;
            st.input_error = None;
        }
        {
            let mut submitted = oc_google.submitted_inputs.lock().unwrap();
            submitted.push("browser".into());
            submitted.push("redirected to".into());
            submitted.push("address bar".into());
            submitted.push("bare_secret_token_42".into());
        }
        // Non-cursor Clack echo, no-space colon echo, and embedded token in an error message:
        ingest_line(&oc_google, "│  bare_secret_token_42", &emit);
        ingest_line(&oc_google, "Enter code:bare_secret_token_42", &emit);
        ingest_line(
            &oc_google,
            "Invalid code \"bare_secret_token_42\": 400",
            &emit,
        );
        ingest_line(
            &oc_google,
            "■  Paste the full URL from the browser's address bar",
            &emit,
        );
        ingest_line(
            &oc_google,
            "◆  If the browser can't reach this machine, paste the URL it was redirected to",
            &emit,
        );
        {
            let st = oc_google.state.lock().unwrap();
            assert!(
                st.needs_input,
                "common words submitted earlier must not suppress ◆ retry prompt"
            );
            assert_eq!(
                st.input_error.as_deref(),
                Some("Paste the full URL from the browser's address bar"),
                "multi-word accidental input must not drop or garble ■ error text"
            );
            assert!(
                st.output.iter().all(|l| !l.contains("bare_secret_token_42")),
                "echoed and embedded bare secret tokens must never leak into output log"
            );
            assert!(
                st.output
                    .iter()
                    .any(|l| l.contains("Invalid code \"[redacted]\": 400")),
                "error lines embedding submitted tokens should remain logged with [redacted]"
            );
            assert!(
                st.output.iter().any(|l| l.contains("address bar")),
                "■ error line must not be dropped when user previously typed 'address bar'"
            );
        }

        // Non-◆ CLI (e.g. Pi) retry prompt ending with a previously submitted word ("here:")
        // must still trigger needs_input because arbitrary space is not a prompt delimiter.
        let pi_retry = make_provider_job(&reg, pi_or.agent_ref.id().clone(), "openrouter", "no-browser", vec![], None);
        {
            let mut submitted = pi_retry.submitted_inputs.lock().unwrap();
            submitted.push("here:".into());
            submitted.push("browser".into());
        }
        ingest_line(
            &pi_retry,
            "Complete sign-in in your browser, or paste the authorization code / redirect URL here:",
            &emit,
        );
        assert!(
            pi_retry.state.lock().unwrap().needs_input,
            "non-◆ retry prompt must not be suppressed by previously submitted trailing word"
        );

        // 6. OpenCode fatal exit skips Clack "└  Failed" outro and prefers ■ error message.
        let oc_fatal = make_provider_job(&reg, oc.clone(), "gitlab", "pkce", vec![], None);
        for line in [
            "┌  Connect an integration",
            "■  Missing GITLAB_OAUTH_CLIENT_ID",
            "└  Failed",
        ] {
            ingest_line(&oc_fatal, line, &emit);
        }
        assert_eq!(
            extract_pty_failure_hint(&oc_fatal.state.lock().unwrap()).as_deref(),
            Some("Missing GITLAB_OAUTH_CLIENT_ID")
        );
        let oc_fatal2 = make_provider_job(&reg, oc.clone(), "github-copilot", "device", vec![], None);
        for line in [
            "┌  Connect an integration",
            "●  Enterprise URL is required",
            "└  Failed",
        ] {
            ingest_line(&oc_fatal2, line, &emit);
        }
        assert_eq!(
            extract_pty_failure_hint(&oc_fatal2.state.lock().unwrap()).as_deref(),
            Some("Enterprise URL is required")
        );

        // 7. send_input clears needs_input and emits strictly BEFORE writing to PTY channel.
        let mgr = LoginManager::new(Arc::new(AccountManager::new(reg.clone())), reg.clone());
        let (in_tx, in_rx) = mpsc::channel::<String>();
        let order_job = Arc::new(make_provider_job(
            &reg,
            oc,
            "google-ai-plan",
            "google",
            vec![],
            Some(in_tx),
        ));
        {
            let mut st = order_job.state.lock().unwrap();
            st.needs_input = true;
            st.prompt = Some("◆  paste".into());
            st.input_error = Some("Old error".into());
        }
        mgr.jobs.lock().unwrap().insert("j-order".into(), order_job);
        let seen_before_pty = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen_clone = seen_before_pty.clone();
        let rx_ref = Arc::new(Mutex::new(in_rx));
        let rx_clone = rx_ref.clone();
        let ordered_emit: LoginEmitFn = Arc::new(move |upd| {
            if !upd.needs_input && rx_clone.lock().unwrap().try_recv().is_err() {
                seen_clone.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        });
        let after = mgr
            .send_input("j-order", "my-secret-token-12345", ordered_emit)
            .unwrap();
        assert!(!after.needs_input);
        assert!(after.input_error.is_none());
        assert!(
            seen_before_pty.load(std::sync::atomic::Ordering::SeqCst),
            "send_input must emit needs_input=false before sending bytes to PTY"
        );
        assert_eq!(
            rx_ref.lock().unwrap().try_recv().ok().as_deref(),
            Some("my-secret-token-12345")
        );
    }
}
