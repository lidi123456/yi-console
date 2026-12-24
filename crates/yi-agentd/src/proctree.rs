//! Kill a tool's whole process tree, not just the direct child.
//!
//! On Windows npm-installed tools are `.cmd` shims started as `cmd /c tool.cmd`, so the direct child is cmd.exe and the
//! real tool is a node.exe under it; `TerminateProcess` on cmd.exe leaves node.exe running as an orphan. Each child goes
//! into its own Job Object with KILL_ON_JOB_CLOSE: killing terminates the job, and closing the handle (drop, or the
//! daemon dying) takes the whole tree down too.
//! On Unix the child leads its own process group and we signal the group.
//! On Linux, long-lived children are spawned from a dedicated immortal OS thread (`yi-proc-spawner`)
//! so `prctl(PR_SET_PDEATHSIG, ...)` in a child process binds to a parent thread that lives for the
//! entire daemon lifetime rather than an ephemeral Tokio worker or blocking pool thread.

use tokio::process::{Child, Command};

/// Run `f` on a dedicated immortal OS thread on Linux so any child process spawned inside `f`
/// inherits a parent thread (`real_parent` TID) that lives for the entire lifetime of this process.
///
/// On Linux, `prctl(PR_SET_PDEATHSIG, sig)` triggers when the parent OS thread that executed
/// `fork`/`clone` terminates — not when the parent process exits. Tokio's multi-threaded runtime
/// detaches worker threads into the blocking pool whenever `tokio::task::block_in_place` runs, and
/// those threads exit after `thread_keep_alive` (10 s by default); `spawn_blocking` and short-lived
/// `std::thread`s are similarly ephemeral. Spawning children from such threads causes any child
/// using `PR_SET_PDEATHSIG` to receive `SIGTERM`/`SIGKILL` while the daemon is still healthy.
///
/// On non-Linux platforms this runs `f` inline.
pub fn run_on_spawner<R: Send + 'static>(f: impl FnOnce() -> R + Send + 'static) -> R {
    #[cfg(target_os = "linux")]
    {
        linux_spawner::run(f)
    }
    #[cfg(not(target_os = "linux"))]
    {
        f()
    }
}

/// Spawn a `tokio::process::Command` from the immortal spawner thread on Linux (entering the
/// caller's current Tokio runtime handle so stdio pipes and `SIGCHLD` register with the caller's
/// runtime), or directly on non-Linux platforms.
pub fn spawn(mut cmd: Command) -> std::io::Result<Child> {
    #[cfg(target_os = "linux")]
    {
        let handle = tokio::runtime::Handle::try_current().ok();
        run_on_spawner(move || {
            let _guard = handle.as_ref().map(tokio::runtime::Handle::enter);
            cmd.spawn()
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        cmd.spawn()
    }
}

/// Configure piped stdout/stderr, spawn a `tokio::process::Command` via [`spawn`] (using the
/// immortal spawner thread on Linux), attach a process-tree guard so the whole tree is cleaned up
/// on drop/cancellation, and collect its output.
pub async fn output(mut cmd: Command) -> std::io::Result<std::process::Output> {
    cmd.stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    prepare(&mut cmd);
    let child = spawn(cmd)?;
    let _tree = Tree::attach(&child);
    child.wait_with_output().await
}

/// Spawn a `std::process::Command` from the immortal spawner thread on Linux, or directly on
/// non-Linux platforms.
#[allow(dead_code)]
pub fn spawn_std(mut cmd: std::process::Command) -> std::io::Result<std::process::Child> {
    #[cfg(target_os = "linux")]
    {
        run_on_spawner(move || cmd.spawn())
    }
    #[cfg(not(target_os = "linux"))]
    {
        cmd.spawn()
    }
}

#[cfg(target_os = "linux")]
mod linux_spawner {
    use std::cell::Cell;
    use std::sync::{mpsc, Mutex, OnceLock};

    type Job = Box<dyn FnOnce() + Send + 'static>;

    thread_local! {
        static ON_SPAWNER: Cell<bool> = const { Cell::new(false) };
    }

    fn sender() -> &'static Mutex<mpsc::Sender<Job>> {
        static TX: OnceLock<Mutex<mpsc::Sender<Job>>> = OnceLock::new();
        TX.get_or_init(|| {
            let (tx, rx) = mpsc::channel::<Job>();
            std::thread::Builder::new()
                .name("yi-proc-spawner".into())
                .spawn(move || {
                    ON_SPAWNER.with(|flag| flag.set(true));
                    while let Ok(job) = rx.recv() {
                        // Never allow a caller panic to terminate this immortal thread; doing so
                        // would trigger PR_SET_PDEATHSIG on every child spawned through it.
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
                    }
                })
                .expect("failed to start Linux process spawner thread");
            Mutex::new(tx)
        })
    }

    pub fn run<R: Send + 'static>(f: impl FnOnce() -> R + Send + 'static) -> R {
        if ON_SPAWNER.with(Cell::get) {
            return f();
        }
        let (done_tx, done_rx) = mpsc::sync_channel::<std::thread::Result<R>>(1);
        let job: Job = Box::new(move || {
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
            let _ = done_tx.send(res);
        });
        {
            let tx = sender().lock().unwrap_or_else(|e| e.into_inner());
            tx.send(job)
                .expect("Linux process spawner thread unexpectedly exited");
        }
        match done_rx
            .recv()
            .expect("Linux process spawner thread dropped reply channel")
        {
            Ok(val) => val,
            Err(payload) => std::panic::resume_unwind(payload),
        }
    }
}

/// Call before spawning
pub fn prepare(cmd: &mut Command) {
    #[cfg(unix)]
    cmd.process_group(0);
    #[cfg(not(unix))]
    let _ = cmd;
}

/// Call before spawning a blocking `std::process::Command`
pub fn prepare_std(cmd: &mut std::process::Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(not(unix))]
    let _ = cmd;
}

/// Owns the process tree of one child. Dropping it kills whatever is still running in the tree
pub struct Tree {
    #[cfg(windows)]
    job: isize,
    #[cfg(unix)]
    pgid: Option<i32>,
}

impl Tree {
    /// Call right after spawning
    pub fn attach(child: &Child) -> Tree {
        #[cfg(windows)]
        {
            Tree { job: win::job_for(child) }
        }
        #[cfg(unix)]
        {
            Tree { pgid: child.id().map(|p| p as i32) }
        }
    }

    /// Call right after spawning a blocking `std::process::Child`
    pub fn attach_std(child: &std::process::Child) -> Tree {
        #[cfg(windows)]
        {
            Tree { job: win::job_for_std(child) }
        }
        #[cfg(unix)]
        {
            Tree { pgid: Some(child.id() as i32) }
        }
    }

    /// Kill every process in the tree (the direct child included)
    pub fn kill(&self) {
        #[cfg(windows)]
        if self.job != 0 {
            unsafe { windows_sys::Win32::System::JobObjects::TerminateJobObject(self.job as _, 1) };
        }
        #[cfg(unix)]
        if let Some(g) = self.pgid {
            unsafe { libc::killpg(g, libc::SIGKILL) };
        }
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        #[cfg(windows)]
        if self.job != 0 {
            // KILL_ON_JOB_CLOSE: closing our only handle kills what's left in the job
            unsafe { windows_sys::Win32::Foundation::CloseHandle(self.job as _) };
        }
        #[cfg(unix)]
        self.kill();
    }
}

/// Every process below `root` (not `root` itself), from one snapshot of the process table; empty when it can't be read
pub fn descendants(root: u32) -> Vec<u32> {
    let pairs = parent_pairs();
    let mut out = vec![];
    let mut frontier = vec![root];
    while let Some(p) = frontier.pop() {
        for &(pid, ppid) in &pairs {
            // pid 0 / self-parented entries would loop forever
            if ppid == p && pid != p && pid != root && !out.contains(&pid) {
                out.push(pid);
                frontier.push(pid);
            }
        }
    }
    out
}

/// (pid, parent pid) of every process
fn parent_pairs() -> Vec<(u32, u32)> {
    #[cfg(windows)]
    {
        win::parent_pairs()
    }
    #[cfg(target_os = "linux")]
    {
        let Ok(dir) = std::fs::read_dir("/proc") else { return vec![] };
        dir.filter_map(|e| {
            let pid: u32 = e.ok()?.file_name().to_str()?.parse().ok()?;
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
            // "pid (comm) state ppid ...": comm may contain spaces and parentheses, so split after the last ')'
            let ppid = stat.rsplit(')').next()?.split_whitespace().nth(1)?.parse().ok()?;
            Some((pid, ppid))
        })
        .collect()
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        let Ok(out) = std::process::Command::new("ps").args(["-A", "-o", "pid=", "-o", "ppid="]).output() else {
            return vec![];
        };
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| {
                let mut it = l.split_whitespace();
                Some((it.next()?.parse().ok()?, it.next()?.parse().ok()?))
            })
            .collect()
    }
}

#[cfg(windows)]
mod win {
    /// Process table from a ToolHelp snapshot
    pub fn parent_pairs() -> Vec<(u32, u32)> {
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
        };
        let mut out = vec![];
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snap == INVALID_HANDLE_VALUE || snap.is_null() {
                return out;
            }
            let mut e: PROCESSENTRY32W = std::mem::zeroed();
            e.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
            let mut ok = Process32FirstW(snap, &mut e) != 0;
            while ok {
                out.push((e.th32ProcessID, e.th32ParentProcessID));
                ok = Process32NextW(snap, &mut e) != 0;
            }
            CloseHandle(snap);
        }
        out
    }

    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };

    /// Create a kill-on-close job holding the child; 0 if that fails (we then fall back to killing the child only)
    pub fn job_for(child: &tokio::process::Child) -> isize {
        let Some(proc) = child.raw_handle() else { return 0 };
        job_for_handle(proc)
    }

    pub fn job_for_std(child: &std::process::Child) -> isize {
        use std::os::windows::io::AsRawHandle;
        job_for_handle(child.as_raw_handle())
    }

    fn job_for_handle(proc: *mut std::ffi::c_void) -> isize {
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return 0;
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const _,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            ) != 0
                && AssignProcessToJobObject(job, proc as _) != 0;
            if !ok {
                crate::warn!("failed to assign process to job object; child processes may remain on stop: {}", std::io::Error::last_os_error());
                CloseHandle(job);
                return 0;
            }
            job as isize
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, BufReader};

    fn alive(pid: u32) -> bool {
        #[cfg(windows)]
        {
            let out = std::process::Command::new("tasklist")
                .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).contains(&format!("\"{pid}\""))
        }
        #[cfg(target_os = "macos")]
        {
            std::process::Command::new("/bin/ps")
                .args(["-o", "stat=", "-p", &pid.to_string()])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| {
                    let s = String::from_utf8_lossy(&o.stdout);
                    let st = s.trim();
                    !st.is_empty() && !st.starts_with('Z')
                })
                .unwrap_or(false)
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            // Reaped by init once its parent is gone; a zombie counts as dead
            std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .map(|s| !s.rsplit(')').next().unwrap_or("").trim_start().starts_with('Z'))
                .unwrap_or(false)
        }
    }

    /// The `cmd /c tool.cmd` -> node.exe shape: killing the tree must take the grandchild too
    #[tokio::test]
    async fn kill_takes_grandchildren() {
        #[cfg(windows)]
        let mut cmd = {
            let mut c = Command::new("cmd");
            // raw_arg: Rust's quoting (\") isn't understood by cmd
            c.raw_arg("/c powershell -NoProfile -Command \"$PID; Start-Sleep 60\"");
            c
        };
        #[cfg(unix)]
        let mut cmd = {
            let mut c = Command::new("sh");
            // The trailing `:` keeps the outer sh from exec'ing, so the sleeper really is a grandchild
            c.args(["-c", "sh -c 'echo $$; exec sleep 60'; :"]);
            c
        };
        cmd.stdin(Stdio::null()).stdout(Stdio::piped()).kill_on_drop(true);
        prepare(&mut cmd);
        let mut child = cmd.spawn().unwrap();
        let tree = Tree::attach(&child);
        let mut out = BufReader::new(child.stdout.take().unwrap()).lines();
        let gc: u32 = out.next_line().await.unwrap().unwrap().trim().parse().unwrap();
        assert_ne!(Some(gc), child.id());
        assert!(alive(gc));
        drop(tree);
        let _ = child.wait().await;
        for _ in 0..50 {
            if !alive(gc) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        panic!("grandchild {gc} survived");
    }

    #[tokio::test]
    async fn descendants_include_grandchildren() {
        #[cfg(windows)]
        let mut cmd = {
            let mut c = Command::new("cmd");
            c.raw_arg("/c powershell -NoProfile -Command \"$PID; Start-Sleep 60\"");
            c
        };
        #[cfg(unix)]
        let mut cmd = {
            let mut c = Command::new("sh");
            c.args(["-c", "sh -c 'echo $$; exec sleep 60'; :"]);
            c
        };
        cmd.stdin(Stdio::null()).stdout(Stdio::piped()).kill_on_drop(true);
        prepare(&mut cmd);
        let mut child = cmd.spawn().unwrap();
        let tree = Tree::attach(&child);
        let mut out = BufReader::new(child.stdout.take().unwrap()).lines();
        let gc: u32 = out.next_line().await.unwrap().unwrap().trim().parse().unwrap();
        let d = descendants(child.id().unwrap());
        assert!(d.contains(&gc), "{gc} not in {d:?}");
        assert!(!d.contains(&child.id().unwrap()));
        drop(tree);
        let _ = child.wait().await;
    }

    #[test]
    fn run_on_spawner_handles_panic_and_reentrancy() {
        assert_eq!(run_on_spawner(|| run_on_spawner(|| 42)), 42);
        let panicked = std::panic::catch_unwind(|| {
            run_on_spawner(|| -> i32 {
                panic!("expected spawner test panic");
            })
        });
        assert!(panicked.is_err());
        assert_eq!(run_on_spawner(|| 99), 99);
    }

    /// On Linux, a child that arms `PR_SET_PDEATHSIG(SIGTERM)` is killed if its spawning OS thread
    /// exits. Spawning via `proctree::spawn_std` must bind it to the immortal spawner thread so it
    /// survives ephemeral caller thread exit.
    #[cfg(target_os = "linux")]
    #[test]
    fn pdeathsig_child_survives_ephemeral_thread_exit() {
        use std::os::unix::process::{CommandExt, ExitStatusExt};
        use std::time::{Duration, Instant};

        fn sleep_with_pdeathsig() -> std::process::Command {
            let mut cmd = std::process::Command::new("sleep");
            cmd.arg("30")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            prepare_std(&mut cmd);
            // Safety: `prctl` is async-signal-safe and `PR_SET_PDEATHSIG` survives `execve`.
            // Pass all 4 variadic `c_ulong` arguments explicitly to satisfy C varargs ABI.
            unsafe {
                cmd.pre_exec(|| {
                    if libc::prctl(
                        libc::PR_SET_PDEATHSIG,
                        libc::SIGTERM as libc::c_ulong,
                        0 as libc::c_ulong,
                        0 as libc::c_ulong,
                        0 as libc::c_ulong,
                    ) != 0
                    {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            cmd
        }

        // Negative control: spawning directly on a short-lived thread causes SIGTERM on thread exit.
        let mut direct_child = std::thread::spawn(|| sleep_with_pdeathsig().spawn().unwrap())
            .join()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let direct_status = loop {
            if let Some(st) = direct_child.try_wait().unwrap() {
                break st;
            }
            assert!(
                Instant::now() < deadline,
                "negative control child did not receive SIGTERM after spawning thread exited"
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(
            direct_status.signal(),
            Some(libc::SIGTERM),
            "expected SIGTERM from PR_SET_PDEATHSIG, got {direct_status:?}"
        );

        // Positive check: spawning via `proctree::spawn_std` from a short-lived thread survives.
        let mut protected_child =
            std::thread::spawn(|| spawn_std(sleep_with_pdeathsig()).unwrap())
                .join()
                .unwrap();
        let tree = Tree::attach_std(&protected_child);
        let pid = protected_child.id();
        std::thread::sleep(Duration::from_millis(250));
        assert!(
            protected_child.try_wait().unwrap().is_none(),
            "child spawned via proctree::spawn_std unexpectedly exited after caller thread exited"
        );
        assert!(alive(pid), "protected child {pid} should still be alive");
        drop(tree);
        let _ = protected_child.wait();
    }

    /// Regression test for `tokio::task::block_in_place` retiring a Tokio worker thread into the
    /// blocking pool and exiting after `thread_keep_alive`: a `PR_SET_PDEATHSIG` child spawned via
    /// `proctree::spawn` must remain alive after the originating Tokio worker retires.
    #[cfg(target_os = "linux")]
    #[test]
    fn pdeathsig_child_survives_tokio_block_in_place_retirement() {
        use std::time::{Duration, Instant};

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_keep_alive(Duration::from_millis(50))
            .enable_all()
            .build()
            .unwrap();

        rt.block_on(async {
            let handle = tokio::spawn(async {
                let origin_tid = unsafe { libc::syscall(libc::SYS_gettid) };
                let mut cmd = Command::new("sleep");
                cmd.arg("30")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .kill_on_drop(true);
                prepare(&mut cmd);
                // Safety: `prctl` is async-signal-safe and `PR_SET_PDEATHSIG` survives `execve`.
                // Pass all 4 variadic `c_ulong` arguments explicitly to satisfy C varargs ABI.
                unsafe {
                    cmd.pre_exec(|| {
                        if libc::prctl(
                            libc::PR_SET_PDEATHSIG,
                            libc::SIGTERM as libc::c_ulong,
                            0 as libc::c_ulong,
                            0 as libc::c_ulong,
                            0 as libc::c_ulong,
                        ) != 0
                        {
                            return Err(std::io::Error::last_os_error());
                        }
                        Ok(())
                    });
                }

                let mut child = super::spawn(cmd).unwrap();
                let tree = Tree::attach(&child);
                let pid = child.id().unwrap();

                // Force this Tokio worker thread out of the core pool and into the blocking pool,
                // where it exits once `thread_keep_alive` (50 ms) elapses.
                tokio::task::block_in_place(|| {
                    std::thread::sleep(Duration::from_millis(10));
                });

                // Yield so the retired worker returns to the blocking pool and exits.
                let tid_path = format!("/proc/self/task/{origin_tid}");
                let retire_deadline = Instant::now() + Duration::from_secs(3);
                while std::path::Path::new(&tid_path).exists() && Instant::now() < retire_deadline {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                assert!(
                    !std::path::Path::new(&tid_path).exists(),
                    "originating Tokio worker thread {origin_tid} did not retire after block_in_place"
                );

                // Give the kernel time to deliver any spurious PR_SET_PDEATHSIG signal.
                tokio::time::sleep(Duration::from_millis(200)).await;
                assert!(
                    child.try_wait().unwrap().is_none(),
                    "child spawned via proctree::spawn exited after Tokio worker {origin_tid} retired"
                );
                assert!(alive(pid), "child {pid} should remain alive");

                drop(tree);
                let _ = child.wait().await;
            });
            handle.await.unwrap();
        });
    }
}
