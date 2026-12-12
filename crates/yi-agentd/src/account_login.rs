//! In-app OAuth / device-code / interactive CLI login orchestrator.
//!
//! Spawns tool native login flows (`codex login --device-auth`, `agy acp --login`,
//! `claude auth login`, etc.), strips ANSI sequences, extracts OAuth URLs and device
//! codes for headless/remote users, accepts pasted callback URLs or codes via RPC,
//! and rolls back HostActive snapshots automatically on failure or cancellation.

use crate::accounts::{ensure_codex_profile_files, AccountManager};
use crate::keyring::KeyringEntry;
use anyhow::{bail, Result};
use portable_pty::{native_pty_system, CommandBuilder, MasterPty, PtySize};
use regex::Regex;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use yi_proto::{
    error_codes, AccountAuthKind, AccountIsolation, AccountLoginUpdate, AccountProfileView,
    AppError, DaemonSettings, ErrorDetail, ToolKind,
};

fn err_detail(e: &anyhow::Error) -> Option<ErrorDetail> {
    e.chain()
        .find_map(|c| c.downcast_ref::<AppError>())
        .and_then(|a| a.detail.clone())
}

pub struct StartLoginRequest {
    pub tool: ToolKind,
    pub mode: Option<String>,
    pub account_id: Option<String>,
    pub label: Option<String>,
}

pub type LoginEmitFn = Arc<dyn Fn(AccountLoginUpdate) + Send + Sync>;
pub type AccountsChangedFn = Arc<dyn Fn(ToolKind, Option<String>, bool) + Send + Sync>;

struct RunningHandles {
    cancel_fn: Option<Box<dyn FnOnce() + Send>>,
    stdin_tx: Option<mpsc::Sender<String>>,
    pty_master: Option<Box<dyn MasterPty + Send>>,
}

struct LoginJob {
    tool: ToolKind,
    target_account_id: Option<String>,
    staging_id: String,
    staging_dir: Option<PathBuf>,
    cleanup_dir_on_abort: bool,
    /// HostActive tools: the home the CLI signs in under (HOME / USERPROFILE / APPDATA... point here), so the
    /// host's own login is never touched while the user signs in
    login_home: Option<PathBuf>,
    /// Antigravity: the host's keyring entries before the sign-in (its CLI always writes the global keyring)
    keyring_backup: Mutex<Option<Vec<KeyringEntry>>>,
    /// Processes the sign-in CLI started (a browser it opened), ended with the staging home on Windows
    spawned: Arc<Mutex<Vec<u32>>>,
    state: Mutex<AccountLoginUpdate>,
    handles: Mutex<RunningHandles>,
}

pub struct LoginManager {
    accounts: Arc<AccountManager>,
    jobs: Mutex<HashMap<String, Arc<LoginJob>>>,
}

impl LoginManager {
    pub fn new(accounts: Arc<AccountManager>) -> Self {
        Self {
            accounts,
            jobs: Mutex::new(HashMap::new()),
        }
    }

    pub fn active_jobs(&self, tool_filter: Option<ToolKind>) -> Vec<AccountLoginUpdate> {
        let g = self.jobs.lock().unwrap();
        g.values()
            .filter(|j| tool_filter.map_or(true, |t| t == j.tool))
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
        if !req.tool.supports_accounts() {
            bail!(AppError::unsupported(
                "account.loginUnsupported",
                "This tool does not support account login",
            ));
        }
        let cap = AccountManager::capability(req.tool);
        if !cap.supports_interactive_login && !cap.supports_device_auth {
            bail!(AppError::unsupported(
                "account.noStandaloneLoginCommand",
                format!(
                    "{} has no standalone login command; sign in via terminal and use Capture Current Login to add the account",
                    req.tool.as_str()
                ),
            )
            .param("tool", req.tool.as_str()));
        }
        let program = crate::tools::resolve(req.tool, settings).ok_or_else(|| {
            AppError::coded(
                error_codes::NOT_FOUND,
                "account.executableNotFound",
                format!("Executable for {} not found", req.tool.as_str()),
            )
            .param("tool", req.tool.as_str())
        })?;
        let isolation = AccountManager::effective_isolation(req.tool, AccountAuthKind::Oauth);

        // HostActive tools swap live host credentials, so disallow overlapping logins per tool.
        if isolation == AccountIsolation::HostActive {
            let g = self.jobs.lock().unwrap();
            if g.values()
                .any(|j| j.tool == req.tool && j.state.lock().unwrap().running)
            {
                bail!(AppError::busy(
                    "account.loginAlreadyRunning",
                    format!(
                        "A login flow for {} is already in progress; finish or cancel it first",
                        req.tool.as_str()
                    ),
                )
                .param("tool", req.tool.as_str()));
            }
        }

        let mode = default_mode(req.tool, req.mode.as_deref());
        let job_id = format!("login_{}", AccountManager::new_account_id());
        let staging_id = req
            .account_id
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(AccountManager::new_account_id);
        let cleanup_dir_on_abort = req.account_id.is_none();

        let (staging_dir, login_home, keyring_backup) = if isolation == AccountIsolation::Isolated {
            let dir = self.accounts.profile_home(req.tool, &staging_id);
            std::fs::create_dir_all(&dir)?;
            if req.tool == ToolKind::Codex {
                ensure_codex_profile_files(&dir, None)?;
            }
            (Some(dir), None, None)
        } else {
            let home = self.accounts.account_dir(req.tool, &staging_id).join("login-home");
            let _ = std::fs::remove_dir_all(&home);
            for sub in ["AppData/Roaming", "AppData/Local", ".local/share", ".config"] {
                std::fs::create_dir_all(home.join(sub))?;
            }
            let backup = (req.tool == ToolKind::Antigravity && crate::accounts::keyring_managed(req.tool))
                .then(|| crate::keyring::snapshot_tool(req.tool).unwrap_or_default());
            (None, Some(home), backup)
        };

        let init_state = AccountLoginUpdate {
            job_id: job_id.clone(),
            tool: req.tool,
            account_id: req.account_id.clone(),
            mode: mode.clone(),
            running: true,
            ok: None,
            url: None,
            code: None,
            prompt: None,
            needs_input: false,
            output: Vec::new(),
            error: None,
            error_detail: None,
            expires_at: None,
            provider_id: None,
        };

        let job = Arc::new(LoginJob {
            tool: req.tool,
            target_account_id: req.account_id.clone(),
            staging_id,
            staging_dir,
            cleanup_dir_on_abort,
            login_home,
            keyring_backup: Mutex::new(keyring_backup),
            spawned: Arc::new(Mutex::new(Vec::new())),
            state: Mutex::new(init_state.clone()),
            handles: Mutex::new(RunningHandles {
                cancel_fn: None,
                stdin_tx: None,
                pty_master: None,
            }),
        });

        self.jobs.lock().unwrap().insert(job_id.clone(), job.clone());
        emit(init_state.clone());

        let mgr = self.clone();
        let label = req.label.clone();
        std::thread::spawn(move || {
            mgr.run_job(job, program, mode, label, emit, on_changed);
        });

        Ok(init_state)
    }

    /// Start an in-app device-code login flow for a multi-provider tool (e.g. OpenCode).
    pub fn start_provider_login(
        self: &Arc<Self>,
        tool: ToolKind,
        provider_id: &str,
        method: &str,
        settings: &DaemonSettings,
        emit: LoginEmitFn,
        on_changed: AccountsChangedFn,
    ) -> Result<AccountLoginUpdate> {
        if !tool.supports_provider_auth() {
            bail!(AppError::unsupported(
                "account.providerAuthUnsupported",
                format!("Provider login is not supported for {}", tool.as_str()),
            )
            .param("tool", tool.as_str()));
        }
        let pid = crate::provider_auth::validate_cli_token(provider_id, "providerId")?;
        let meth = crate::provider_auth::validate_cli_token(method, "method")?;
        let program = crate::tools::resolve(tool, settings).ok_or_else(|| {
            AppError::coded(
                error_codes::NOT_FOUND,
                "account.executableNotFound",
                format!("Executable for {} not found", tool.as_str()),
            )
            .param("tool", tool.as_str())
        })?;

        let job_id = uuid::Uuid::new_v4().to_string();
        let init_state = AccountLoginUpdate {
            job_id: job_id.clone(),
            tool,
            account_id: None,
            mode: meth.clone(),
            running: true,
            ok: None,
            url: None,
            code: None,
            prompt: None,
            needs_input: false,
            output: Vec::new(),
            error: None,
            error_detail: None,
            expires_at: None,
            provider_id: Some(pid.clone()),
        };

        let job = Arc::new(LoginJob {
            tool,
            target_account_id: None,
            staging_id: job_id.clone(),
            staging_dir: None,
            cleanup_dir_on_abort: false,
            login_home: None,
            keyring_backup: Mutex::new(None),
            spawned: Arc::new(Mutex::new(Vec::new())),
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
                .any(|j| j.tool == tool && j.state.lock().unwrap().running)
            {
                bail!(AppError::coded(
                    error_codes::CONFLICT,
                    "account.loginAlreadyRunning",
                    format!(
                        "A login flow is already running for {}; finish or cancel it first",
                        tool.as_str()
                    ),
                )
                .param("tool", tool.as_str()));
            }
            g.insert(job_id.clone(), job.clone());
        }
        emit(init_state.clone());

        let mgr = self.clone();
        std::thread::spawn(move || {
            mgr.run_provider_job(job, program, pid, meth, emit, on_changed);
        });

        Ok(init_state)
    }

    fn run_provider_job(
        &self,
        job: Arc<LoginJob>,
        program: PathBuf,
        provider_id: String,
        method: String,
        emit: LoginEmitFn,
        on_changed: AccountsChangedFn,
    ) {
        let res = match job.tool {
            ToolKind::Opencode => {
                let args = ["auth", "login", provider_id.as_str(), "--method", method.as_str()];
                self.run_pty(&job, &program, &args, &emit)
            }
            ToolKind::Pi => {
                let args = ["auth", "login", provider_id.as_str(), "--no-browser"];
                self.run_pty(&job, &program, &args, &emit)
            }
            _ => Err(anyhow::anyhow!("unsupported provider auth tool")),
        };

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
                    st.error = None;
                    st.error_detail = None;
                    st.clone()
                };
                emit(updated);
                on_changed(job.tool, None, false);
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
                    st.error = Some(err.to_string());
                    st.error_detail = err_detail(&err);
                    st.clone()
                };
                emit(updated);
            }
        }
    }

    pub fn send_input(&self, job_id: &str, input: &str, emit: LoginEmitFn) -> Result<AccountLoginUpdate> {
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
        tx.send(input.to_string()).map_err(|_| {
            AppError::disconnected(
                "account.loginInputClosed",
                "Login process closed its input stream",
            )
        })?;
        let updated = {
            let mut st = job.state.lock().unwrap();
            st.needs_input = false;
            st.clone()
        };
        emit(updated.clone());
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
            let dir = self.accounts.account_dir(job.tool, &job.staging_id);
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
        let res = match (job.tool, mode.as_str()) {
            (ToolKind::Codex, "device_auth") => self.run_piped(
                &job,
                &program,
                &["login", "--device-auth"],
                &emit,
            ),
            (ToolKind::Antigravity, _) => self.run_piped(
                &job,
                &program,
                &["acp", "--login"],
                &emit,
            ),
            (ToolKind::Cursor, _) => self.run_piped(&job, &program, &["login"], &emit),
            // qodercli login with NO_BROWSER prints the sign-in URL and polls; it needs no input
            (ToolKind::Qoder, _) => self.run_piped(&job, &program, &["login"], &emit),
            (ToolKind::Kiro, _) => self.run_pty(&job, &program, &["login", "--license", "free", "--use-device-flow"], &emit),
            (ToolKind::Codex, _) => self.run_pty(&job, &program, &["login"], &emit),
            (ToolKind::Claude, _) => self.run_pty(&job, &program, &["auth", "login"], &emit),
            _ => self.run_pty(&job, &program, &["login"], &emit),
        };

        // Ignore post-cancel completion races cleanly.
        if !job.state.lock().unwrap().running {
            return;
        }

        match res {
            Ok(()) => {
                match self.finalize_success(&job, label.as_deref()) {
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
                        on_changed(job.tool, Some(acc_id), host_switched);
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
                }
            }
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
        let isolation = AccountManager::effective_isolation(job.tool, AccountAuthKind::Oauth);
        if isolation == AccountIsolation::Isolated {
            let dir = job.staging_dir.as_ref().ok_or_else(|| {
                AppError::i18n(
                    "account.missingCredentialsDir",
                    "Missing account credentials directory",
                )
            })?;
            let has_creds = match job.tool {
                ToolKind::Codex => dir.join("auth.json").is_file(),
                ToolKind::Claude => dir.join(".credentials.json").is_file(),
                ToolKind::Qoder => dir.join(".auth/user").is_file(),
                _ => true,
            };
            if !has_creds {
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
                job.tool,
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
            let snap = self.accounts.take_snapshot_in_home(job.tool, home);
            if let Ok(snap) = &snap {
                // While the login home still exists: Kiro's email comes from `kiro-cli whoami` in it
                self.accounts.learn_kiro_email(job.tool, snap, Some(home));
            }
            // Put the host's keyring back first, whatever happens next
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
            if job.tool == ToolKind::Cursor && crate::accounts::cursor_snapshot_is_api_key(&snap) {
                bail!(AppError::unauthorized(
                    "account.loginNoWebOauthCredentials",
                    "Login process did not produce web OAuth credentials; please try again",
                ));
            }
            // Signing in again to the host's current account refreshes the host too; any other account is only saved
            let refresh_host = job
                .target_account_id
                .as_deref()
                .is_some_and(|id| self.accounts.active_account_id(job.tool).as_deref() == Some(id));
            let host_snap = refresh_host.then(|| snap.clone());
            let view = self.accounts.save_oauth_from_dir(
                job.tool,
                job.target_account_id.as_deref(),
                label,
                None,
                Some(snap),
                false,
            )?;
            if let Some(snap) = host_snap {
                self.accounts.restore_host_snapshot(job.tool, &snap)?;
            }
            Ok((view, refresh_host))
        }
    }

    fn restore_host_keyring(&self, job: &LoginJob) {
        if let Some(entries) = job.keyring_backup.lock().unwrap().take() {
            self.accounts.bump_host_epoch(job.tool);
            let _ = crate::keyring::restore_tool(job.tool, &entries);
            self.accounts.bump_host_epoch(job.tool);
        }
    }

    /// A sign-in of `tool` is running: for a system-wide tool its CLI may be writing the host's credentials
    pub fn login_running(&self, tool: ToolKind) -> bool {
        self.jobs.lock().unwrap().values().any(|j| j.tool == tool && j.state.lock().unwrap().running)
    }

    fn resolve_env(&self, job: &LoginJob) -> (Vec<(&'static str, String)>, Vec<&'static str>) {
        let mut sets = Vec::new();
        let mut unsets = Vec::new();
        if let Some(home) = &job.login_home {
            let h = |sub: &str| home.join(sub).display().to_string();
            sets.push(("HOME", home.display().to_string()));
            sets.push(("USERPROFILE", home.display().to_string()));
            sets.push(("APPDATA", h("AppData/Roaming")));
            sets.push(("LOCALAPPDATA", h("AppData/Local")));
            sets.push(("XDG_DATA_HOME", h(".local/share")));
            sets.push(("XDG_CONFIG_HOME", h(".config")));
            unsets.extend(["HOMEDRIVE", "HOMEPATH", "CURSOR_CONFIG_DIR"]);
        }
        match job.tool {
            ToolKind::Codex => {
                if let Some(dir) = &job.staging_dir {
                    sets.push(("CODEX_HOME", dir.display().to_string()));
                }
                unsets.extend(["OPENAI_API_KEY", "OPENAI_BASE_URL"]);
            }
            ToolKind::Claude => {
                if let Some(dir) = &job.staging_dir {
                    sets.push(("CLAUDE_CONFIG_DIR", dir.display().to_string()));
                }
                unsets.extend(["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_BASE_URL"]);
            }
            ToolKind::Antigravity => {
                unsets.extend(["GEMINI_API_KEY", "GOOGLE_API_KEY"]);
            }
            ToolKind::Qoder => {
                if let Some(dir) = &job.staging_dir {
                    sets.push(("QODER_CONFIG_DIR", dir.display().to_string()));
                }
                sets.push(("NO_BROWSER", "true".into()));
                unsets.push("QODER_PERSONAL_ACCESS_TOKEN");
            }
            ToolKind::Cursor => {
                sets.push(("NO_OPEN_BROWSER", "1".into()));
                // Files under the login home, never the system keychain
                sets.push(("AGENT_CLI_CREDENTIAL_STORE", "file".into()));
                unsets.extend(["CURSOR_API_KEY", "CURSOR_AUTH_TOKEN"]);
            }
            _ => {}
        }
        (sets, unsets)
    }

    fn run_piped(
        &self,
        job: &Arc<LoginJob>,
        program: &PathBuf,
        args: &[&str],
        emit: &LoginEmitFn,
    ) -> Result<()> {
        let args_owned: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
        let mut cmd = crate::adapters::std_command(program, &args_owned);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }
        let (sets, unsets) = self.resolve_env(job);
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
        args: &[&str],
        emit: &LoginEmitFn,
    ) -> Result<()> {
        let pty = native_pty_system();
        let pair = pty.openpty(PtySize {
            rows: 30,
            // Wide enough that ConPTY doesn't wrap long authorization URLs across lines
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
        let (sets, unsets) = self.resolve_env(job);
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
        let writer: Arc<Mutex<Box<dyn Write + Send>>> = Arc::new(Mutex::new(pair.master.take_writer()?));
        let (tx, rx) = mpsc::channel::<String>();
        let w_in = writer.clone();
        std::thread::spawn(move || {
            while let Ok(line) = rx.recv() {
                let mut w = w_in.lock().unwrap();
                if w.write_all(line.as_bytes()).is_err() || w.write_all(b"\r").is_err() || w.flush().is_err() {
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
        // someone answers; a real terminal (xterm.js) does that, here we answer "row 1, column 1"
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
            if let Some(hint) = job.state.lock().unwrap().output.last().cloned() {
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

fn default_mode(tool: ToolKind, req: Option<&str>) -> String {
    if let Some(m) = req.filter(|s| !s.trim().is_empty()) {
        return m.to_string();
    }
    match tool {
        ToolKind::Codex | ToolKind::Kiro => "device_auth".into(),
        ToolKind::Antigravity => "oauth".into(),
        _ => "interactive".into(),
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

fn ingest_line(job: &LoginJob, raw_line: &str, emit: &LoginEmitFn) {
    let clean = strip_ansi(raw_line).trim().to_string();
    if clean.is_empty() {
        return;
    }
    let updated = {
        let mut st = job.state.lock().unwrap();
        if st.output.len() >= 100 {
            st.output.remove(0);
        }
        st.output.push(clean.clone());
        // The first sign-in URL wins; local callback servers (http://localhost:1455) aren't one
        if st.url.is_none() {
            if let Some(u) = extract_url(&clean).filter(|u| !is_local_url(u)) {
                st.url = Some(u);
            }
        }
        if st.expires_at.is_none() {
            if let Some(mins) = expiry_minutes(&clean) {
                st.expires_at = Some(crate::util::now_ms() + mins as i64 * 60_000);
            }
        }
        if let Some(c) = extract_device_code(&clean) {
            st.code = Some(c);
        }
        let low = clean.to_ascii_lowercase();
        let needs_manual_input = if st.provider_id.is_none() {
            low.contains("paste")
                || low.contains("enter code")
                || low.contains("authorization code")
                || low.contains("press enter")
        } else if st.tool == ToolKind::Pi && st.code.is_none() {
            // Pi device-code notices say "Open <url> and enter code: <code>" (not a stdin prompt);
            // only genuine callback-URL paste prompts (e.g. openai / google-ai-ultra) request manual input.
            low.contains("paste") || low.contains("redirect url") || low.contains("callback url")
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
/// there, Chrome / Edge make a fresh profile inside it), and those processes keep files open: end them first
fn remove_login_home(home: &std::path::Path, spawned: &Mutex<Vec<u32>>, url: Option<&str>) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // The browser's main process doesn't name the profile dir in its command line; it's a child of the CLI
        // (or of a `cmd /c start` the CLI ran), recorded while the sign-in ran
        for pid in std::mem::take(&mut *spawned.lock().unwrap()) {
            let _ = Command::new("taskkill")
                .args(["/F", "/T", "/PID", &pid.to_string()])
                .creation_flags(0x0800_0000)
                .output();
        }
        // A browser opened through a short-lived helper (`cmd /c start`) isn't below the CLI any more: it's the one
        // whose command line is the sign-in URL (`chrome.exe --single-argument <url>`) or names the staging home
        let q = |v: &str| v.replace('\'', "''");
        let p = q(&home.display().to_string());
        let u = url.map(q).unwrap_or_else(|| p.clone());
        let script = format!(
            "Get-CimInstance Win32_Process | ? {{ $_.ProcessId -ne $PID -and $_.CommandLine -and ($_.CommandLine.Contains('{p}') -or $_.CommandLine.Contains('{u}')) }} | % {{ taskkill /F /T /PID $_.ProcessId 2>&1 | Out-Null }}"
        );
        let _ = Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .creation_flags(0x0800_0000)
            .output();
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    #[cfg(not(windows))]
    {
        let _ = url;
        drop(spawned.lock().unwrap().drain(..));
    }
    // Processes that just ended can hold files for a moment
    for _ in 0..10 {
        if std::fs::remove_dir_all(home).is_ok() || !home.exists() {
            break;
        }
        // Windows creates system + hidden INetCache folders in there, which remove_dir_all can't delete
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

/// Windows, sign-ins in a staging home: note every process below the CLI while it runs (see `remove_login_home`)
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

/// "expires in 15 minutes" (Codex device auth) -> 15
fn expiry_minutes(line: &str) -> Option<u64> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"(?i)expires?\s+in\s+(\d{1,3})\s*(?:minutes?|mins?)\b").unwrap());
    re.captures(line)?[1].parse().ok()
}

fn extract_device_code(line: &str) -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    // Codex device-auth uses uppercase alphanumeric segments like ABCD-12345.
    let re = RE.get_or_init(|| Regex::new(r"\b([A-Z0-9]{4,5}-[A-Z0-9]{4,6})\b").unwrap());
    // Kiro's URL carries it (`...device?user_code=MJCG-RMTN`); otherwise look outside URLs (a pty may put both on one line)
    static URL_RE: OnceLock<Regex> = OnceLock::new();
    let url_re = URL_RE.get_or_init(|| Regex::new(r"https?://\S+").unwrap());
    for u in url_re.find_iter(line) {
        if let Some(c) = u.as_str().split("user_code=").nth(1) {
            let c: String = c.chars().take_while(|ch| ch.is_ascii_alphanumeric() || *ch == '-').collect();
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
    // Generic fallback for device-code notices with non-hyphenated / numeric / lowercase codes
    // (e.g. `Open <url> and enter code: 12345678` or `Enter code: abcd1234`).
    static ENTER_CODE_RE: OnceLock<Regex> = OnceLock::new();
    let enter_re = ENTER_CODE_RE
        .get_or_init(|| Regex::new(r"(?i)\benter\s+code\s*:\s*([A-Za-z0-9][A-Za-z0-9_-]{3,31})\b").unwrap());
    if let Some(cap) = enter_re.captures(&line) {
        return Some(cap[1].to_string());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(extract_device_code("https://auth.openai.com/codex/device?x=ABCD-EFGH1"), None);
        assert_eq!(expiry_minutes("2. Enter this one-time code (expires in 15 minutes)"), Some(15));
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

    #[test]
    fn extracts_opencode_device_code_without_requesting_stdin_input() {
        let sample = concat!(
            "┌  Connect an integration\n",
            "●  Enter code: SPFD-TSHH\n",
            "●  https://opencode.ai/console/device?user_code=SPFD-TSHH&client_id=opencode-cli\n",
            "◇  Waiting for authorization...\n",
        );
        let init = AccountLoginUpdate {
            job_id: "j1".into(),
            tool: ToolKind::Opencode,
            account_id: None,
            mode: "device".into(),
            running: true,
            ok: None,
            url: None,
            code: None,
            prompt: None,
            needs_input: false,
            output: Vec::new(),
            error: None,
            error_detail: None,
            expires_at: None,
            provider_id: Some("opencode".into()),
        };
        let job = LoginJob {
            tool: ToolKind::Opencode,
            target_account_id: None,
            staging_id: "j1".into(),
            staging_dir: None,
            cleanup_dir_on_abort: false,
            login_home: None,
            keyring_backup: Mutex::new(None),
            spawned: Arc::new(Mutex::new(Vec::new())),
            state: Mutex::new(init),
            handles: Mutex::new(RunningHandles {
                cancel_fn: None,
                stdin_tx: None,
                pty_master: None,
            }),
        };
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
    }

    #[test]
    fn extracts_pi_device_code_and_browser_paste_flows() {
        let make_job = |pid: &str| {
            let init = AccountLoginUpdate {
                job_id: format!("pi-{pid}"),
                tool: ToolKind::Pi,
                account_id: None,
                mode: "no-browser".into(),
                running: true,
                ok: None,
                url: None,
                code: None,
                prompt: None,
                needs_input: false,
                output: Vec::new(),
                error: None,
                error_detail: None,
                expires_at: None,
                provider_id: Some(pid.into()),
            };
            LoginJob {
                tool: ToolKind::Pi,
                target_account_id: None,
                staging_id: format!("pi-{pid}"),
                staging_dir: None,
                cleanup_dir_on_abort: false,
                login_home: None,
                keyring_backup: Mutex::new(None),
                spawned: Arc::new(Mutex::new(Vec::new())),
                state: Mutex::new(init),
                handles: Mutex::new(RunningHandles {
                    cancel_fn: None,
                    stdin_tx: None,
                    pty_master: None,
                }),
            }
        };
        let emit: LoginEmitFn = Arc::new(|_| {});

        // 1. Device code flow (openai-codex): extracts URL & code, must NOT prompt for stdin
        let codex_job = make_job("openai-codex");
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

        // 2. Browser + paste redirect URL flow (openai / google-ai-ultra): extracts URL and enables paste input
        let oai_job = make_job("openai");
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

        // 3. Non-standard Pi device code (numeric/lowercase, no hyphen): extracted and must NOT trigger paste input
        let num_job = make_job("custom-device");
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
        let google_job = make_job("google-ai-ultra");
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
}
