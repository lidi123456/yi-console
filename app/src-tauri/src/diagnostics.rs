//! Lightweight crash, WebView2 failure, and lifecycle diagnostics for the Tauri desktop shell.
//!
//! Release builds on Windows run with `windows_subsystem = "windows"`, so stderr and panic messages are lost unless
//! written to disk. Everything logs to `<app_data_dir>/app-crash.log` (rotating once past 2 MiB) using poison-safe
//! locks so diagnostics never panic or abort the app.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
#[cfg(windows)]
use std::sync::atomic::AtomicIsize;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;

struct LogSink {
    path: PathBuf,
    file: Option<File>,
    written: u64,
}

static SINK: OnceLock<Mutex<LogSink>> = OnceLock::new();
static HOOKS_INSTALLED: AtomicBool = AtomicBool::new(false);
static CACHED_PID: AtomicU32 = AtomicU32::new(0);
#[cfg(windows)]
static RAW_LOG_HANDLE: AtomicIsize = AtomicIsize::new(0);

#[cfg(windows)]
fn set_raw_handle(file: Option<&File>) {
    use std::os::windows::io::AsRawHandle;
    let raw = file.map(|f| f.as_raw_handle() as isize).unwrap_or(0);
    RAW_LOG_HANDLE.store(raw, Ordering::Release);
}

#[cfg(not(windows))]
fn set_raw_handle(_file: Option<&File>) {}

/// Fixed-capacity, allocation-free stack buffer used by the Windows SEH filter so crash logging
/// never touches the allocator or blocks on a mutex.
#[cfg(any(windows, test))]
struct StackBuf<const N: usize> {
    buf: [u8; N],
    len: usize,
}

#[cfg(any(windows, test))]
impl<const N: usize> StackBuf<N> {
    const fn new() -> Self {
        Self {
            buf: [0u8; N],
            len: 0,
        }
    }

    fn push_bytes(&mut self, bytes: &[u8]) {
        let avail = N.saturating_sub(self.len);
        let n = bytes.len().min(avail);
        self.buf[self.len..self.len + n].copy_from_slice(&bytes[..n]);
        self.len += n;
    }

    fn push_str(&mut self, s: &str) {
        self.push_bytes(s.as_bytes());
    }

    fn push_u32_dec(&mut self, mut v: u32) {
        let mut tmp = [0u8; 10];
        let mut i = tmp.len();
        if v == 0 {
            self.push_bytes(b"0");
            return;
        }
        while v > 0 && i > 0 {
            i -= 1;
            tmp[i] = b'0' + (v % 10) as u8;
            v /= 10;
        }
        self.push_bytes(&tmp[i..]);
    }

    fn push_hex_u32(&mut self, v: u32) {
        const HEX: &[u8; 16] = b"0123456789ABCDEF";
        let mut out = [0u8; 10];
        out[0] = b'0';
        out[1] = b'x';
        for i in 0..8 {
            let shift = (7 - i) * 4;
            out[2 + i] = HEX[((v >> shift) & 0xF) as usize];
        }
        self.push_bytes(&out);
    }

    fn push_hex_usize(&mut self, v: usize) {
        const HEX: &[u8; 16] = b"0123456789ABCDEF";
        let digits = std::mem::size_of::<usize>() * 2;
        self.push_bytes(b"0x");
        for i in 0..digits {
            let shift = (digits - 1 - i) * 4;
            let nibble = ((v >> shift) & 0xF) as usize;
            self.push_bytes(&[HEX[nibble]]);
        }
    }

    fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

#[cfg(any(windows, test))]
#[derive(Clone, Copy)]
enum SehDetail {
    Record { code: u32, flags: u32, addr: usize },
    NullRecord,
    NullPointers,
}

#[cfg(any(windows, test))]
fn format_seh_line(buf: &mut StackBuf<192>, pid: u32, detail: SehDetail) {
    buf.push_str("[pid=");
    buf.push_u32_dec(pid);
    buf.push_str("] [windows.seh] ");
    match detail {
        SehDetail::Record { code, flags, addr } => {
            buf.push_str("code=");
            buf.push_hex_u32(code);
            buf.push_str(" flags=");
            buf.push_hex_u32(flags);
            buf.push_str(" addr=");
            buf.push_hex_usize(addr);
        }
        SehDetail::NullRecord => buf.push_str("null ExceptionRecord"),
        SehDetail::NullPointers => buf.push_str("null EXCEPTION_POINTERS"),
    }
    buf.push_bytes(b"\n");
}

fn default_log_path() -> PathBuf {
    #[cfg(windows)]
    if let Some(dir) = std::env::var_os("APPDATA").filter(|v| !v.is_empty()) {
        return PathBuf::from(dir).join("dev.yiconsole.app").join("app-crash.log");
    }
    #[cfg(target_os = "macos")]
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(home)
            .join("Library")
            .join("Application Support")
            .join("dev.yiconsole.app")
            .join("app-crash.log");
    }
    std::env::temp_dir().join("yi-console-app-crash.log")
}

fn sink() -> &'static Mutex<LogSink> {
    SINK.get_or_init(|| {
        Mutex::new(LogSink {
            path: default_log_path(),
            file: None,
            written: 0,
        })
    })
}

fn lock_sink() -> std::sync::MutexGuard<'static, LogSink> {
    sink().lock().unwrap_or_else(|e| e.into_inner())
}

fn rotate_if_needed(path: &Path) {
    if let Ok(meta) = std::fs::metadata(path) {
        if meta.len() >= MAX_LOG_BYTES {
            let backup = path.with_extension("log.1");
            let _ = std::fs::remove_file(&backup);
            let _ = std::fs::rename(path, backup);
        }
    }
}

fn open_append(path: &Path) -> Option<(File, u64)> {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    rotate_if_needed(path);
    let file = OpenOptions::new().create(true).append(true).open(path).ok()?;
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    Some((file, len))
}

fn timestamp_utc() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs();
    let ms = now.subsec_millis();
    // Civil date from Unix days (Howard Hinnant's algorithm)
    let z = (secs / 86_400) as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    let rem = secs % 86_400;
    let hh = rem / 3600;
    let mm = (rem % 3600) / 60;
    let ss = rem % 60;
    format!("{year:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}.{ms:03}Z")
}

/// Write one structured diagnostic line to `app-crash.log`. Never panics.
pub fn log_event(category: &str, detail: &str) {
    let line = format!("{} [pid={}] [{}] {}\n", timestamp_utc(), std::process::id(), category, detail);
    let mut g = lock_sink();
    if g.file.is_none() || g.written >= MAX_LOG_BYTES {
        set_raw_handle(None);
        g.file = None;
        if let Some((f, len)) = open_append(&g.path) {
            set_raw_handle(Some(&f));
            g.file = Some(f);
            g.written = len;
        }
    }
    if let Some(f) = g.file.as_mut() {
        if f.write_all(line.as_bytes()).is_ok() {
            let _ = f.flush();
            g.written = g.written.saturating_add(line.len() as u64);
        }
    }
}

/// Bind `app-crash.log` to Tauri's `app_data_dir` once resolved and record a startup marker.
pub fn init(data_dir: &Path, version: &str) {
    CACHED_PID.store(std::process::id(), Ordering::Relaxed);
    {
        let mut g = lock_sink();
        set_raw_handle(None);
        g.path = data_dir.join("app-crash.log");
        g.file = None;
        g.written = 0;
    }
    log_event(
        "lifecycle.start",
        &format!(
            "version={} os={} arch={}",
            version,
            std::env::consts::OS,
            std::env::consts::ARCH
        ),
    );
}

/// Install process-wide panic and (on Windows) unhandled SEH exception hooks as early as possible.
pub fn install_early_hooks() {
    if HOOKS_INSTALLED.swap(true, Ordering::SeqCst) {
        return;
    }
    CACHED_PID.store(std::process::id(), Ordering::Relaxed);
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let tname = thread.name().unwrap_or("<unnamed>");
        let loc = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "<unknown>".into());
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "<non-string panic payload>".into()
        };
        let bt = std::backtrace::Backtrace::force_capture();
        log_event(
            "rust.panic",
            &format!("thread={tname} location={loc} msg={payload}\n{bt}"),
        );
        prev(info);
    }));
    #[cfg(windows)]
    win::install_seh_filter();
}

#[cfg(windows)]
mod win {
    use super::{format_seh_line, log_event, AtomicU64, Ordering, SehDetail, StackBuf, CACHED_PID, RAW_LOG_HANDLE};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::WriteFile;
    use windows::Win32::System::Diagnostics::Debug::{
        SetUnhandledExceptionFilter, EXCEPTION_CONTINUE_SEARCH, EXCEPTION_POINTERS,
    };

    /// Lock-free, allocation-free SEH crash writer using the cached raw Win32 handle so crashes during
    /// heap corruption, stack overflow, or while `SINK` is locked never deadlock or recursively fault.
    unsafe extern "system" fn seh_filter(info: *const EXCEPTION_POINTERS) -> i32 {
        let raw = RAW_LOG_HANDLE.load(Ordering::Acquire);
        if raw == 0 || raw == -1 {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        let detail = if info.is_null() {
            SehDetail::NullPointers
        } else {
            let rec = (*info).ExceptionRecord;
            if rec.is_null() {
                SehDetail::NullRecord
            } else {
                SehDetail::Record {
                    code: (*rec).ExceptionCode.0 as u32,
                    flags: (*rec).ExceptionFlags,
                    addr: (*rec).ExceptionAddress as usize,
                }
            }
        };
        let mut buf = StackBuf::<192>::new();
        format_seh_line(&mut buf, CACHED_PID.load(Ordering::Relaxed), detail);
        let mut written = 0u32;
        let _ = WriteFile(
            HANDLE(raw as *mut std::ffi::c_void),
            Some(buf.as_bytes()),
            Some(std::ptr::addr_of_mut!(written)),
            None,
        );
        EXCEPTION_CONTINUE_SEARCH
    }

    pub(super) fn install_seh_filter() {
        unsafe {
            SetUnhandledExceptionFilter(Some(seh_filter));
        }
    }

    /// Rate limiter for main WebView2 renderer auto-reload (max 3 reloads in any 60s sliding window).
    static RELOAD_TIMES: Mutex<Vec<Instant>> = Mutex::new(Vec::new());
    static LAST_MEM_LOW: AtomicU64 = AtomicU64::new(0);

    fn allow_auto_reload() -> bool {
        let now = Instant::now();
        let mut g = RELOAD_TIMES.lock().unwrap_or_else(|e| e.into_inner());
        g.retain(|t| now.duration_since(*t) < Duration::from_secs(60));
        if g.len() >= 3 {
            return false;
        }
        g.push(now);
        true
    }

    pub struct ProcessFailedInfo {
        pub desc: String,
        /// True when the top-level document can no longer render (main renderer or browser process exited).
        pub is_main_page_fatal: bool,
        /// True when `CoreWebView2::Reload` is appropriate to recover the main app webview (`RenderProcessExited` only).
        pub reloadable: bool,
    }

    pub(super) fn classify_process_failed_kind(kind: i32) -> (&'static str, bool, bool) {
        use webview2_com::Microsoft::Web::WebView2::Win32::{
            COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED,
            COREWEBVIEW2_PROCESS_FAILED_KIND_FRAME_RENDER_PROCESS_EXITED,
            COREWEBVIEW2_PROCESS_FAILED_KIND_GPU_PROCESS_EXITED,
            COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED,
            COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE,
            COREWEBVIEW2_PROCESS_FAILED_KIND_UTILITY_PROCESS_EXITED,
        };
        if kind == COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED.0 {
            ("BrowserProcessExited", true, false)
        } else if kind == COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED.0 {
            ("RenderProcessExited", true, true)
        } else if kind == COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE.0 {
            // Transient UI/diff stalls or sleep-wake pauses can fire RenderProcessUnresponsive; log without hard reload.
            ("RenderProcessUnresponsive", false, false)
        } else if kind == COREWEBVIEW2_PROCESS_FAILED_KIND_FRAME_RENDER_PROCESS_EXITED.0 {
            ("FrameRenderProcessExited", false, false)
        } else if kind == COREWEBVIEW2_PROCESS_FAILED_KIND_UTILITY_PROCESS_EXITED.0 {
            ("UtilityProcessExited", false, false)
        } else if kind == COREWEBVIEW2_PROCESS_FAILED_KIND_GPU_PROCESS_EXITED.0 {
            ("GpuProcessExited", false, false)
        } else {
            ("Other", false, false)
        }
    }

    pub fn describe_process_failed(
        args: &webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2ProcessFailedEventArgs,
    ) -> ProcessFailedInfo {
        use webview2_com::Microsoft::Web::WebView2::Win32::{
            ICoreWebView2ProcessFailedEventArgs2, COREWEBVIEW2_PROCESS_FAILED_KIND,
            COREWEBVIEW2_PROCESS_FAILED_REASON,
        };
        use windows::core::Interface;

        let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND(0);
        let _ = unsafe { args.ProcessFailedKind(&mut kind) };
        let (kind_name, is_main_page_fatal, reloadable) = classify_process_failed_kind(kind.0);
        let mut extra = String::new();
        if let Ok(args2) = args.cast::<ICoreWebView2ProcessFailedEventArgs2>() {
            let mut reason = COREWEBVIEW2_PROCESS_FAILED_REASON(0);
            let mut exit_code = 0i32;
            if unsafe { args2.Reason(&mut reason) }.is_ok() {
                extra.push_str(&format!(" reason={}", reason.0));
            }
            if unsafe { args2.ExitCode(&mut exit_code) }.is_ok() {
                extra.push_str(&format!(" exitCode={exit_code}"));
            }
        }
        ProcessFailedInfo {
            desc: format!("kind={}({}){}", kind_name, kind.0, extra),
            is_main_page_fatal,
            reloadable,
        }
    }

    /// Attach `ProcessFailed` logging + rate-limited renderer auto-reload on the main WebView2.
    pub fn setup_main_webview_guards(w: &tauri::WebviewWindow) {
        let _ = w.with_webview(|pw| {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
                use webview2_com::ProcessFailedEventHandler;
                let Ok(core) = pw.controller().CoreWebView2() else {
                    return;
                };
                let mut token = 0i64;
                let handler = ProcessFailedEventHandler::create(Box::new(|sender, args| {
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let Some(args) = args else {
                            log_event("webview2.processFailed", "label=main args=none");
                            return;
                        };
                        let info = describe_process_failed(&args);
                        if info.reloadable && allow_auto_reload() {
                            log_event(
                                "webview2.processFailed",
                                &format!("label=main {} action=reload", info.desc),
                            );
                            if let Some(core) = sender {
                                let _ = core.Reload();
                            }
                        } else {
                            log_event(
                                "webview2.processFailed",
                                &format!("label=main {} action=none", info.desc),
                            );
                        }
                    }));
                    Ok(())
                }));
                if let Err(e) = core.add_ProcessFailed(&handler, &mut token) {
                    log_event("webview2.hookError", &format!("label=main add_ProcessFailed failed: {e}"));
                }
            }));
        });
    }

    /// Hint WebView2 to release idle caches when the main window is minimized, and restore Normal when active.
    pub fn set_main_memory_usage_low(w: &tauri::WebviewWindow, low: bool) {
        let target_flag = if low { 2u64 } else { 1u64 };
        if LAST_MEM_LOW.swap(target_flag, Ordering::AcqRel) == target_flag {
            return;
        }
        let _ = w.with_webview(move |pw| {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
                use webview2_com::Microsoft::Web::WebView2::Win32::{
                    ICoreWebView2_19, COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW,
                    COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL,
                };
                use windows::core::Interface;
                let Ok(core) = pw.controller().CoreWebView2() else {
                    return;
                };
                if let Ok(core19) = core.cast::<ICoreWebView2_19>() {
                    let level = if low {
                        COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW
                    } else {
                        COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL
                    };
                    let _ = core19.SetMemoryUsageTargetLevel(level);
                }
            }));
        });
    }
}

#[cfg(windows)]
pub use win::{describe_process_failed, set_main_memory_usage_low, setup_main_webview_guards};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamp_format_is_rfc3339_utc() {
        let ts = timestamp_utc();
        assert!(ts.ends_with('Z'), "{ts}");
        assert_eq!(ts.len(), 24, "{ts}");
        assert_eq!(&ts[4..5], "-");
        assert_eq!(&ts[7..8], "-");
        assert_eq!(&ts[10..11], "T");
        assert_eq!(&ts[13..14], ":");
        assert_eq!(&ts[16..17], ":");
        assert_eq!(&ts[19..20], ".");
    }

    #[test]
    fn seh_stack_formatter_produces_no_alloc_ascii_lines() {
        let mut buf = StackBuf::<192>::new();
        format_seh_line(
            &mut buf,
            4242,
            SehDetail::Record {
                code: 0xC000_0005,
                flags: 0x0000_0001,
                addr: 0x1234,
            },
        );
        let s = std::str::from_utf8(buf.as_bytes()).unwrap();
        assert!(s.starts_with("[pid=4242] [windows.seh] code=0xC0000005 flags=0x00000001 addr=0x"), "{s}");
        assert!(s.ends_with("1234\n"), "{s}");

        let mut buf_null = StackBuf::<192>::new();
        format_seh_line(&mut buf_null, 0, SehDetail::NullRecord);
        assert_eq!(
            std::str::from_utf8(buf_null.as_bytes()).unwrap(),
            "[pid=0] [windows.seh] null ExceptionRecord\n"
        );
    }

    #[cfg(windows)]
    #[test]
    fn process_failed_classification_only_reloads_on_render_exit() {
        use webview2_com::Microsoft::Web::WebView2::Win32::{
            COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED,
            COREWEBVIEW2_PROCESS_FAILED_KIND_FRAME_RENDER_PROCESS_EXITED,
            COREWEBVIEW2_PROCESS_FAILED_KIND_GPU_PROCESS_EXITED,
            COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED,
            COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE,
            COREWEBVIEW2_PROCESS_FAILED_KIND_UTILITY_PROCESS_EXITED,
        };

        assert_eq!(
            win::classify_process_failed_kind(COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED.0),
            ("RenderProcessExited", true, true)
        );
        assert_eq!(
            win::classify_process_failed_kind(COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED.0),
            ("BrowserProcessExited", true, false)
        );
        assert_eq!(
            win::classify_process_failed_kind(COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE.0),
            ("RenderProcessUnresponsive", false, false)
        );
        assert_eq!(
            win::classify_process_failed_kind(COREWEBVIEW2_PROCESS_FAILED_KIND_FRAME_RENDER_PROCESS_EXITED.0),
            ("FrameRenderProcessExited", false, false)
        );
        assert_eq!(
            win::classify_process_failed_kind(COREWEBVIEW2_PROCESS_FAILED_KIND_GPU_PROCESS_EXITED.0),
            ("GpuProcessExited", false, false)
        );
        assert_eq!(
            win::classify_process_failed_kind(COREWEBVIEW2_PROCESS_FAILED_KIND_UTILITY_PROCESS_EXITED.0),
            ("UtilityProcessExited", false, false)
        );
    }
}
