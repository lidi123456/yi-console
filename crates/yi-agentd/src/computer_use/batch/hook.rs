//! Host-side low-level emergency stop hook, modifier key release, UIPI elevation detection,
//! and live window-at-point lookup.
//!
//! - Windows installs `WH_KEYBOARD_LL` + `WH_MOUSE_LL` on a dedicated OS thread with a message
//!   loop so callbacks never block (`LowLevelHooksTimeout`), ignores `LLKHF_INJECTED` /
//!   `LLMHF_INJECTED`, reinstalls fresh per run, and releases stuck modifiers on stop.
//! - macOS installs a listen-only `CGEventTap` on a dedicated `CFRunLoop` thread (filtering
//!   synthetic process-sourced events, auto-re-enabling on timeout, and degrading gracefully to
//!   the session interrupt / pause controls when unsigned `yi-agentd` lacks Input Monitoring),
//!   clears stuck modifier flags via `CGEventPost`, and resolves foreground / point windows via
//!   `CGWindowListCopyWindowInfo`.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::Notify;

/// Reason why the emergency stop hook triggered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopTrigger {
    None = 0,
    DoubleEscape = 1,
    HumanInput = 2,
    HookLost = 3,
}

impl StopTrigger {
    pub fn from_u64(v: u64) -> Self {
        match v {
            1 => Self::DoubleEscape,
            2 => Self::HumanInput,
            3 => Self::HookLost,
            _ => Self::None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::None => "none",
            Self::DoubleEscape => "double_escape",
            Self::HumanInput => "human_input",
            Self::HookLost => "hook_lost",
        }
    }
}

/// Shared signal watched by an active computer-use batch or session guard.
pub struct EmergencyStopSignal {
    stopped: AtomicBool,
    trigger: AtomicU64,
    notify: Notify,
}

impl EmergencyStopSignal {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            stopped: AtomicBool::new(false),
            trigger: AtomicU64::new(0),
            notify: Notify::new(),
        })
    }

    pub fn fire(&self, reason: StopTrigger) {
        self.trigger
            .compare_exchange(0, reason as u64, Ordering::AcqRel, Ordering::Acquire)
            .ok();
        if !self.stopped.swap(true, Ordering::AcqRel) {
            self.notify.notify_waiters();
        }
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    pub fn trigger(&self) -> StopTrigger {
        StopTrigger::from_u64(self.trigger.load(Ordering::Acquire))
    }

    pub async fn notified(&self) {
        let notified = self.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.is_stopped() {
            return;
        }
        notified.await;
    }
}

/// Double-Escape detector state (pure logic, unit-tested across all platforms).
#[derive(Default)]
pub struct DoubleEscTracker {
    last_esc_ms: AtomicU64,
}

impl DoubleEscTracker {
    pub const WINDOW_MS: u64 = 600;

    pub const fn new() -> Self {
        Self {
            last_esc_ms: AtomicU64::new(0),
        }
    }

    /// Record a non-injected Escape press at `now_ms`. Returns true on the 2nd press within `WINDOW_MS`.
    pub fn record_press(&self, now_ms: u64) -> bool {
        let prev = self.last_esc_ms.swap(now_ms, Ordering::AcqRel);
        prev > 0 && now_ms.saturating_sub(prev) <= Self::WINDOW_MS
    }
}

/// RAII guard for a per-run host low-level hook registration.
pub struct HookGuard {
    #[cfg(windows)]
    entry_id: u64,
    #[cfg(target_os = "macos")]
    shared: Arc<mac_hook::MacHookShared>,
    #[cfg(target_os = "macos")]
    join: Option<std::thread::JoinHandle<()>>,
    #[cfg(not(any(windows, target_os = "macos")))]
    _marker: (),
}

impl HookGuard {
    /// Register low-level keyboard/mouse emergency stop watching for one batch.
    /// Double-Esc is always watched; physical mouse/keyboard yield is dynamically controlled by `stop_on_human_input`.
    pub fn install(signal: Arc<EmergencyStopSignal>, stop_on_human_input: Arc<AtomicBool>) -> Self {
        #[cfg(windows)]
        {
            win::install(signal, stop_on_human_input)
        }
        #[cfg(target_os = "macos")]
        {
            mac_hook::install(signal, stop_on_human_input)
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        {
            let _ = (signal, stop_on_human_input);
            Self { _marker: () }
        }
    }
}

impl Drop for HookGuard {
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            win::uninstall(self.entry_id);
        }
        #[cfg(target_os = "macos")]
        {
            mac_hook::uninstall(&self.shared, self.join.take());
        }
    }
}

/// Release any modifier keys (`Ctrl`, `Alt`/`Option`, `Shift`, `Win`/`Cmd`) currently stuck down after an abort.
pub fn release_stuck_modifiers() {
    #[cfg(windows)]
    win::release_stuck_modifiers();
    #[cfg(target_os = "macos")]
    mac_hook::release_stuck_modifiers();
}

/// Return `(root_window_id, pid)` for the window under screen coordinate `(x, y)`.
pub fn window_at_point(x: i32, y: i32) -> Option<(u64, u32)> {
    #[cfg(windows)]
    {
        win::window_at_point(x, y)
    }
    #[cfg(target_os = "macos")]
    {
        mac_hook::window_at_point(x, y)
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = (x, y);
        None
    }
}

/// Return `(root_window_id, pid)` for the current foreground window.
pub fn foreground_window_info() -> Option<(u64, u32)> {
    #[cfg(windows)]
    {
        win::foreground_window_info()
    }
    #[cfg(target_os = "macos")]
    {
        mac_hook::foreground_window_info()
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        None
    }
}

/// True if the foreground window runs at a higher elevation (UIPI) than this daemon process.
pub fn is_foreground_elevated() -> bool {
    #[cfg(windows)]
    {
        win::is_foreground_elevated()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Best-effort attempt to restore a previously foreground window after temporary foreground escalation.
pub fn restore_foreground_window(window_id: u64, _pid: u32) {
    #[cfg(windows)]
    {
        win::restore_foreground_window(window_id);
    }
    #[cfg(not(windows))]
    {
        let _ = window_id;
    }
}

#[cfg(windows)]
mod win {
    use super::*;
    use std::sync::{Mutex, OnceLock};
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, GetLastError, LPARAM, LRESULT, POINT, WPARAM,
    };
    use windows_sys::Win32::Security::{
        GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetCurrentThreadId, OpenProcess, OpenProcessToken,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP,
        VK_CONTROL, VK_ESCAPE, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_MENU, VK_RCONTROL,
        VK_RMENU, VK_RSHIFT, VK_RWIN, VK_SHIFT,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, GetAncestor, GetForegroundWindow, GetWindowThreadProcessId, IsWindow,
        MsgWaitForMultipleObjects, PeekMessageW, PostThreadMessageW, SetForegroundWindow,
        SetWindowsHookExW, UnhookWindowsHookEx, WindowFromPoint, GA_ROOT, HHOOK, KBDLLHOOKSTRUCT,
        LLKHF_INJECTED, LLMHF_INJECTED, MSG, MSLLHOOKSTRUCT, PM_NOREMOVE, PM_REMOVE, QS_ALLINPUT,
        WH_KEYBOARD_LL, WH_MOUSE_LL, WM_KEYDOWN, WM_LBUTTONDOWN, WM_MBUTTONDOWN, WM_MOUSEWHEEL,
        WM_QUIT, WM_RBUTTONDOWN, WM_SYSKEYDOWN,
    };

    /// Brief startup grace so releasing Enter or a button click never self-cancels a fresh batch.
    /// Double-Esc still fires immediately from t=0ms.
    const HUMAN_INPUT_GRACE_MS: u64 = 250;

    struct SessionHookEntry {
        id: u64,
        signal: Arc<EmergencyStopSignal>,
        stop_on_human_input: Arc<AtomicBool>,
        installed_at_ms: u64,
    }

    #[derive(Default)]
    struct HookHub {
        next_id: u64,
        entries: Vec<SessionHookEntry>,
        thread_id: u32,
        shutdown: Option<Arc<AtomicBool>>,
        join: Option<std::thread::JoinHandle<()>>,
    }

    static HOOK_HUB: OnceLock<Mutex<HookHub>> = OnceLock::new();
    static ESC_TRACKER: DoubleEscTracker = DoubleEscTracker::new();

    fn hub() -> &'static Mutex<HookHub> {
        HOOK_HUB.get_or_init(|| Mutex::new(HookHub::default()))
    }

    unsafe extern "system" fn kb_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code >= 0 && (wparam as u32 == WM_KEYDOWN || wparam as u32 == WM_SYSKEYDOWN) {
            let kb = &*(lparam as *const KBDLLHOOKSTRUCT);
            // Strictly ignore injected synthetic events so SendInput never self-triggers stop.
            if (kb.flags & LLKHF_INJECTED) == 0 {
                if let Ok(guard) = hub().try_lock() {
                    if !guard.entries.is_empty() {
                        let now = crate::util::now_ms().max(1) as u64;
                        if kb.vkCode == VK_ESCAPE as u32 {
                            // Single shared hook thread counts each physical Esc press once.
                            if ESC_TRACKER.record_press(now) {
                                for entry in &guard.entries {
                                    entry.signal.fire(StopTrigger::DoubleEscape);
                                }
                            }
                        } else {
                            for entry in &guard.entries {
                                if entry.stop_on_human_input.load(Ordering::Acquire)
                                    && now.saturating_sub(entry.installed_at_ms)
                                        >= HUMAN_INPUT_GRACE_MS
                                {
                                    entry.signal.fire(StopTrigger::HumanInput);
                                }
                            }
                        }
                    }
                }
            }
        }
        CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam)
    }

    unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code >= 0
            && matches!(
                wparam as u32,
                WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_MOUSEWHEEL
            )
        {
            let ms = &*(lparam as *const MSLLHOOKSTRUCT);
            if (ms.flags & LLMHF_INJECTED) == 0 {
                if let Ok(guard) = hub().try_lock() {
                    if !guard.entries.is_empty() {
                        let now = crate::util::now_ms().max(1) as u64;
                        for entry in &guard.entries {
                            if entry.stop_on_human_input.load(Ordering::Acquire)
                                && now.saturating_sub(entry.installed_at_ms) >= HUMAN_INPUT_GRACE_MS
                            {
                                entry.signal.fire(StopTrigger::HumanInput);
                            }
                        }
                    }
                }
            }
        }
        CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam)
    }

    pub fn install(signal: Arc<EmergencyStopSignal>, stop_on_human_input: Arc<AtomicBool>) -> HookGuard {
        let mut g = hub().lock().unwrap();
        g.next_id = g.next_id.wrapping_add(1).max(1);
        let entry_id = g.next_id;
        g.entries.push(SessionHookEntry {
            id: entry_id,
            signal: signal.clone(),
            stop_on_human_input,
            installed_at_ms: crate::util::now_ms().max(1) as u64,
        });

        let need_spawn = g.join.is_none();
        if !need_spawn {
            return HookGuard { entry_id };
        }

        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_thr = shutdown.clone();
        let (tid_tx, tid_rx) = std::sync::mpsc::channel::<u32>();
        let join = std::thread::Builder::new()
            .name("yi-cu-ll-hook".into())
            .spawn(move || unsafe {
                // Force-create this thread's Win32 message queue BEFORE publishing `tid` so
                // `PostThreadMessageW(WM_QUIT)` can never silently fail on a fast uninstall.
                let mut msg: MSG = std::mem::zeroed();
                let _ = PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_NOREMOVE);

                let tid = GetCurrentThreadId();
                if shutdown_thr.load(Ordering::Acquire) {
                    let _ = tid_tx.send(0);
                    return;
                }
                let h_kb: HHOOK =
                    SetWindowsHookExW(WH_KEYBOARD_LL, Some(kb_proc), std::ptr::null_mut(), 0);
                let h_ms: HHOOK =
                    SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), std::ptr::null_mut(), 0);
                let _ = tid_tx.send(tid);
                if h_kb.is_null() {
                    crate::warn!("failed to install WH_KEYBOARD_LL emergency stop hook");
                    if let Ok(guard) = hub().lock() {
                        for entry in &guard.entries {
                            entry.signal.fire(StopTrigger::HookLost);
                        }
                    }
                } else {
                    while !shutdown_thr.load(Ordering::Acquire) {
                        // Wake immediately on any queued message/hook callback or every 50ms
                        // to re-check `shutdown_thr` so teardown can never deadlock.
                        let _ = MsgWaitForMultipleObjects(0, std::ptr::null(), 0, 50, QS_ALLINPUT);
                        let mut quit = false;
                        while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                            if msg.message == WM_QUIT {
                                quit = true;
                                break;
                            }
                        }
                        if quit {
                            break;
                        }
                    }
                }
                if !h_kb.is_null() {
                    UnhookWindowsHookEx(h_kb);
                }
                if !h_ms.is_null() {
                    UnhookWindowsHookEx(h_ms);
                }
            })
            .ok();

        g.shutdown = Some(shutdown);
        g.join = join;
        // Release mutex while awaiting thread startup so `kb_proc`/`mouse_proc` never block on us.
        drop(g);

        let tid = tid_rx
            .recv_timeout(std::time::Duration::from_millis(500))
            .unwrap_or(0);
        if tid != 0 {
            let mut g = hub().lock().unwrap();
            g.thread_id = tid;
        }
        HookGuard { entry_id }
    }

    pub fn uninstall(entry_id: u64) {
        let teardown = {
            let mut g = hub().lock().unwrap();
            g.entries.retain(|e| e.id != entry_id);
            if g.entries.is_empty() {
                let tid = g.thread_id;
                g.thread_id = 0;
                Some((tid, g.shutdown.take(), g.join.take()))
            } else {
                None
            }
        };
        if let Some((tid, shutdown, join)) = teardown {
            if let Some(flag) = shutdown {
                flag.store(true, Ordering::Release);
            }
            if tid != 0 {
                unsafe {
                    for _ in 0..3 {
                        if PostThreadMessageW(tid, WM_QUIT, 0, 0) != 0 {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                }
                if let Some(h) = join {
                    let _ = h.join();
                }
            }
            // If `tid == 0` (startup timed out or spawn failed), do not block Tokio worker on
            // `join()`; the background thread observes `shutdown == true` and exits cleanly.
        }
    }

    pub fn release_stuck_modifiers() {
        let mods = [
            VK_CONTROL, VK_LCONTROL, VK_RCONTROL, VK_MENU, VK_LMENU, VK_RMENU, VK_SHIFT,
            VK_LSHIFT, VK_RSHIFT, VK_LWIN, VK_RWIN,
        ];
        let mut inputs: Vec<INPUT> = Vec::new();
        unsafe {
            for vk in mods {
                if (GetAsyncKeyState(vk as i32) as u16 & 0x8000) != 0 {
                    inputs.push(INPUT {
                        r#type: INPUT_KEYBOARD,
                        Anonymous: INPUT_0 {
                            ki: KEYBDINPUT {
                                wVk: vk,
                                wScan: 0,
                                dwFlags: KEYEVENTF_KEYUP,
                                time: 0,
                                dwExtraInfo: 0,
                            },
                        },
                    });
                }
            }
            if !inputs.is_empty() {
                SendInput(
                    inputs.len() as u32,
                    inputs.as_ptr(),
                    std::mem::size_of::<INPUT>() as i32,
                );
            }
        }
    }

    pub fn window_at_point(x: i32, y: i32) -> Option<(u64, u32)> {
        unsafe {
            let hwnd = WindowFromPoint(POINT { x, y });
            if hwnd.is_null() {
                return None;
            }
            let root = GetAncestor(hwnd, GA_ROOT);
            let target = if root.is_null() { hwnd } else { root };
            let mut pid = 0u32;
            GetWindowThreadProcessId(target, &mut pid);
            Some((target as usize as u64, pid))
        }
    }

    pub fn foreground_window_info() -> Option<(u64, u32)> {
        unsafe {
            let hwnd = GetForegroundWindow();
            if hwnd.is_null() {
                return None;
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, &mut pid);
            Some((hwnd as usize as u64, pid))
        }
    }

    pub fn restore_foreground_window(window_id: u64) {
        if window_id == 0 {
            return;
        }
        unsafe {
            let hwnd = window_id as usize as windows_sys::Win32::Foundation::HWND;
            if IsWindow(hwnd) != 0 {
                let _ = SetForegroundWindow(hwnd);
            }
        }
    }

    unsafe fn token_is_elevated(proc_handle: windows_sys::Win32::Foundation::HANDLE) -> Option<bool> {
        let mut token = std::ptr::null_mut();
        if OpenProcessToken(proc_handle, TOKEN_QUERY, &mut token) == 0 || token.is_null() {
            return None;
        }
        let mut elev: TOKEN_ELEVATION = std::mem::zeroed();
        let mut ret_len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            (&mut elev as *mut TOKEN_ELEVATION).cast(),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        );
        CloseHandle(token);
        (ok != 0).then_some(elev.TokenIsElevated != 0)
    }

    pub fn is_foreground_elevated() -> bool {
        unsafe {
            // If yi-agentd itself is already elevated, UIPI does not block automating elevated windows.
            if token_is_elevated(GetCurrentProcess()).unwrap_or(false) {
                return false;
            }
            let Some((_, fg_pid)) = foreground_window_info() else {
                return false;
            };
            if fg_pid == 0 || fg_pid == std::process::id() {
                return false;
            }
            let proc_handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, fg_pid);
            if proc_handle.is_null() {
                return GetLastError() == ERROR_ACCESS_DENIED;
            }
            let elevated = token_is_elevated(proc_handle);
            let err = GetLastError();
            CloseHandle(proc_handle);
            match elevated {
                Some(v) => v,
                None => err == ERROR_ACCESS_DENIED,
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod mac_hook {
    use super::*;
    use std::ffi::c_void;
    use std::ptr;
    use std::sync::atomic::AtomicPtr;

    type CFTypeRef = *const c_void;
    type CFArrayRef = *const c_void;
    type CFDictionaryRef = *const c_void;
    type CFMachPortRef = *mut c_void;
    type CFRunLoopRef = *mut c_void;
    type CFRunLoopSourceRef = *mut c_void;
    type CFStringRef = *const c_void;
    type CGEventTapProxy = *mut c_void;
    type CGEventRef = *mut c_void;
    type CGEventMask = u64;
    type CGEventFlags = u64;

    const HUMAN_INPUT_GRACE_MS: u64 = 250;
    const K_CG_SESSION_EVENT_TAP: u32 = 1;
    const K_CG_HEAD_INSERT_EVENT_TAP: u32 = 0;
    const K_CG_EVENT_TAP_OPTION_LISTEN_ONLY: u32 = 1;
    const K_CG_HID_EVENT_TAP: u32 = 0;

    const K_CG_EVENT_LEFT_MOUSE_DOWN: u32 = 1;
    const K_CG_EVENT_RIGHT_MOUSE_DOWN: u32 = 3;
    const K_CG_EVENT_KEY_DOWN: u32 = 10;
    const K_CG_EVENT_FLAGS_CHANGED: u32 = 12;
    const K_CG_EVENT_SCROLL_WHEEL: u32 = 22;
    const K_CG_EVENT_OTHER_MOUSE_DOWN: u32 = 25;
    const K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT: u32 = 0xFFFF_FFFE;

    const K_CG_KEYBOARD_EVENT_KEYCODE: u32 = 9;
    const K_CG_EVENT_SOURCE_UNIX_PROCESS_ID: u32 = 41;
    const K_VK_ESCAPE: i64 = 53;

    const K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION: i32 = 0;
    const MODIFIER_FLAGS_MASK: u64 = 0x001E_0000; // Shift | Control | Option | Command

    const K_CG_WINDOW_LIST_ON_SCREEN_ONLY: u32 = 1 << 0;
    const K_CG_WINDOW_LIST_EXCLUDE_DESKTOP: u32 = 1 << 4;
    const K_CF_NUMBER_SINT64_TYPE: isize = 4;
    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct CGPoint {
        x: f64,
        y: f64,
    }

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct CGSize {
        width: f64,
        height: f64,
    }

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct CGRect {
        origin: CGPoint,
        size: CGSize,
    }

    type CGEventTapCallBack = unsafe extern "C" fn(
        proxy: CGEventTapProxy,
        event_type: u32,
        event: CGEventRef,
        user_info: *mut c_void,
    ) -> CGEventRef;

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGEventTapCreate(
            tap: u32,
            place: u32,
            options: u32,
            events_of_interest: CGEventMask,
            callback: CGEventTapCallBack,
            user_info: *mut c_void,
        ) -> CFMachPortRef;
        fn CGEventTapEnable(tap: CFMachPortRef, enable: bool);
        fn CGEventGetIntegerValueField(event: CGEventRef, field: u32) -> i64;
        fn CGEventSourceFlagsState(state_id: i32) -> CGEventFlags;
        fn CGEventCreate(source: *const c_void) -> CGEventRef;
        fn CGEventSetType(event: CGEventRef, event_type: u32);
        fn CGEventSetFlags(event: CGEventRef, flags: CGEventFlags);
        fn CGEventPost(tap: u32, event: CGEventRef);
        fn CGWindowListCopyWindowInfo(option: u32, relative_to: u32) -> CFArrayRef;
        fn CGRectMakeWithDictionaryRepresentation(dict: CFDictionaryRef, rect: *mut CGRect) -> bool;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        static kCFRunLoopCommonModes: CFStringRef;
        static kCFRunLoopDefaultMode: CFStringRef;
        fn CFMachPortCreateRunLoopSource(
            allocator: *const c_void,
            port: CFMachPortRef,
            order: isize,
        ) -> CFRunLoopSourceRef;
        fn CFRunLoopGetCurrent() -> CFRunLoopRef;
        fn CFRunLoopAddSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: CFStringRef);
        fn CFRunLoopRunInMode(
            mode: CFStringRef,
            seconds: f64,
            return_after_source_handled: bool,
        ) -> i32;
        fn CFRunLoopStop(rl: CFRunLoopRef);
        fn CFRunLoopWakeUp(rl: CFRunLoopRef);
        fn CFRetain(cf: CFTypeRef) -> CFTypeRef;
        fn CFRelease(cf: CFTypeRef);
        fn CFArrayGetCount(the_array: CFArrayRef) -> isize;
        fn CFArrayGetValueAtIndex(the_array: CFArrayRef, idx: isize) -> *const c_void;
        fn CFDictionaryGetValue(the_dict: CFDictionaryRef, key: *const c_void) -> *const c_void;
        fn CFNumberGetValue(number: CFTypeRef, the_type: isize, value_ptr: *mut c_void) -> bool;
        fn CFStringCreateWithBytes(
            alloc: *const c_void,
            bytes: *const u8,
            num_bytes: isize,
            encoding: u32,
            is_external: bool,
        ) -> CFStringRef;
    }

    pub struct MacHookShared {
        shutdown: AtomicBool,
        run_loop: std::sync::atomic::AtomicUsize,
    }

    impl MacHookShared {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                shutdown: AtomicBool::new(false),
                run_loop: std::sync::atomic::AtomicUsize::new(0),
            })
        }
    }

    struct TapContext {
        signal: Arc<EmergencyStopSignal>,
        stop_on_human_input: Arc<AtomicBool>,
        installed_at_ms: u64,
        esc: DoubleEscTracker,
        tap_port: AtomicPtr<c_void>,
    }

    unsafe extern "C" fn tap_callback(
        _proxy: CGEventTapProxy,
        event_type: u32,
        event: CGEventRef,
        user_info: *mut c_void,
    ) -> CGEventRef {
        if user_info.is_null() {
            return event;
        }
        let ctx = &*(user_info as *const TapContext);
        if event_type == K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT {
            let port = ctx.tap_port.load(Ordering::Acquire);
            if !port.is_null() {
                CGEventTapEnable(port, true);
            }
            return event;
        }
        if event.is_null() {
            return event;
        }
        // Real HID hardware events carry source Unix PID 0; synthetic events from cua-driver carry a non-zero PID.
        let src_pid = CGEventGetIntegerValueField(event, K_CG_EVENT_SOURCE_UNIX_PROCESS_ID);
        if src_pid != 0 {
            return event;
        }
        let now = crate::util::now_ms().max(1) as u64;
        if event_type == K_CG_EVENT_KEY_DOWN {
            let keycode = CGEventGetIntegerValueField(event, K_CG_KEYBOARD_EVENT_KEYCODE);
            if keycode == K_VK_ESCAPE {
                if ctx.esc.record_press(now) {
                    ctx.signal.fire(StopTrigger::DoubleEscape);
                }
            } else if ctx.stop_on_human_input.load(Ordering::Acquire)
                && now.saturating_sub(ctx.installed_at_ms) >= HUMAN_INPUT_GRACE_MS
            {
                ctx.signal.fire(StopTrigger::HumanInput);
            }
        } else if matches!(
            event_type,
            K_CG_EVENT_LEFT_MOUSE_DOWN
                | K_CG_EVENT_RIGHT_MOUSE_DOWN
                | K_CG_EVENT_OTHER_MOUSE_DOWN
                | K_CG_EVENT_SCROLL_WHEEL
        ) && ctx.stop_on_human_input.load(Ordering::Acquire)
            && now.saturating_sub(ctx.installed_at_ms) >= HUMAN_INPUT_GRACE_MS
        {
            ctx.signal.fire(StopTrigger::HumanInput);
        }
        event
    }

    pub fn install(signal: Arc<EmergencyStopSignal>, stop_on_human_input: Arc<AtomicBool>) -> HookGuard {
        let shared = MacHookShared::new();
        let shared_thr = shared.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<bool>();
        let join = std::thread::Builder::new()
            .name("yi-cu-cg-tap".into())
            .spawn(move || unsafe {
                if shared_thr.shutdown.load(Ordering::Acquire) {
                    let _ = ready_tx.send(false);
                    return;
                }
                let ctx = Box::new(TapContext {
                    signal,
                    stop_on_human_input,
                    installed_at_ms: crate::util::now_ms().max(1) as u64,
                    esc: DoubleEscTracker::default(),
                    tap_port: AtomicPtr::new(ptr::null_mut()),
                });
                let ctx_ptr = Box::into_raw(ctx);
                let mask: CGEventMask = (1u64 << K_CG_EVENT_KEY_DOWN)
                    | (1u64 << K_CG_EVENT_LEFT_MOUSE_DOWN)
                    | (1u64 << K_CG_EVENT_RIGHT_MOUSE_DOWN)
                    | (1u64 << K_CG_EVENT_OTHER_MOUSE_DOWN)
                    | (1u64 << K_CG_EVENT_SCROLL_WHEEL);
                let tap = CGEventTapCreate(
                    K_CG_SESSION_EVENT_TAP,
                    K_CG_HEAD_INSERT_EVENT_TAP,
                    K_CG_EVENT_TAP_OPTION_LISTEN_ONLY,
                    mask,
                    tap_callback,
                    ctx_ptr.cast(),
                );
                if tap.is_null() {
                    // Unsigned yi-agentd may not hold Input Monitoring / Accessibility directly on macOS
                    // (grants belong to CuaDriver.app); degrade cleanly to session interrupt / pause controls.
                    crate::info!("macOS CGEventTap unavailable (lacks Input Monitoring); relying on session interrupt/pause controls");
                    let _ = ready_tx.send(false);
                    drop(Box::from_raw(ctx_ptr));
                    return;
                }
                (*ctx_ptr).tap_port.store(tap, Ordering::Release);
                let src = CFMachPortCreateRunLoopSource(ptr::null(), tap, 0);
                let rl = CFRunLoopGetCurrent();
                if src.is_null() || rl.is_null() {
                    let _ = ready_tx.send(false);
                    if !src.is_null() {
                        CFRelease(src.cast());
                    }
                    CFRelease(tap.cast());
                    drop(Box::from_raw(ctx_ptr));
                    return;
                }
                if !shared_thr.shutdown.load(Ordering::Acquire) {
                    CFRetain(rl.cast());
                    shared_thr.run_loop.store(rl as usize, Ordering::Release);
                    CFRunLoopAddSource(rl, src, kCFRunLoopCommonModes);
                    CGEventTapEnable(tap, true);
                    let _ = ready_tx.send(true);
                    // Short 50ms slices ensure a stop signal racing before the first slice can
                    // never deadlock `uninstall`.
                    while !shared_thr.shutdown.load(Ordering::Acquire) {
                        CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.05, false);
                    }
                    CGEventTapEnable(tap, false);
                } else {
                    let _ = ready_tx.send(false);
                }
                // Release retained run loop if `uninstall` did not already take ownership.
                let leftover = shared_thr.run_loop.swap(0, Ordering::AcqRel);
                if leftover != 0 {
                    CFRelease((leftover as CFRunLoopRef).cast());
                }
                CFRelease(src.cast());
                CFRelease(tap.cast());
                drop(Box::from_raw(ctx_ptr));
            })
            .ok();

        let ready = ready_rx
            .recv_timeout(std::time::Duration::from_millis(500))
            .unwrap_or(false);
        HookGuard {
            shared,
            join: if ready { join } else { None },
        }
    }

    pub fn uninstall(shared: &MacHookShared, join: Option<std::thread::JoinHandle<()>>) {
        shared.shutdown.store(true, Ordering::Release);
        let rl_addr = shared.run_loop.swap(0, Ordering::AcqRel);
        if rl_addr != 0 {
            unsafe {
                let rl = rl_addr as CFRunLoopRef;
                CFRunLoopStop(rl);
                CFRunLoopWakeUp(rl);
                CFRelease(rl.cast());
            }
        }
        if let Some(h) = join {
            let _ = h.join();
        }
    }

    pub fn release_stuck_modifiers() {
        unsafe {
            let flags = CGEventSourceFlagsState(K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION);
            if (flags & MODIFIER_FLAGS_MASK) == 0 {
                return;
            }
            let ev = CGEventCreate(ptr::null());
            if !ev.is_null() {
                CGEventSetType(ev, K_CG_EVENT_FLAGS_CHANGED);
                CGEventSetFlags(ev, 0);
                CGEventPost(K_CG_HID_EVENT_TAP, ev);
                CFRelease(ev.cast());
            }
        }
    }

    unsafe fn cf_str(s: &str) -> CFStringRef {
        CFStringCreateWithBytes(
            ptr::null(),
            s.as_ptr(),
            s.len() as isize,
            K_CF_STRING_ENCODING_UTF8,
            false,
        )
    }

    unsafe fn dict_i64(dict: CFDictionaryRef, key: CFStringRef) -> Option<i64> {
        let val = CFDictionaryGetValue(dict, key.cast());
        if val.is_null() {
            return None;
        }
        let mut out: i64 = 0;
        if CFNumberGetValue(val, K_CF_NUMBER_SINT64_TYPE, (&mut out as *mut i64).cast()) {
            Some(out)
        } else {
            None
        }
    }

    fn query_windows(point: Option<(f64, f64)>) -> Option<(u64, u32)> {
        unsafe {
            let list = CGWindowListCopyWindowInfo(
                K_CG_WINDOW_LIST_ON_SCREEN_ONLY | K_CG_WINDOW_LIST_EXCLUDE_DESKTOP,
                0,
            );
            if list.is_null() {
                return None;
            }
            let k_layer = cf_str("kCGWindowLayer");
            let k_num = cf_str("kCGWindowNumber");
            let k_pid = cf_str("kCGWindowOwnerPID");
            let k_bounds = cf_str("kCGWindowBounds");

            let count = CFArrayGetCount(list);
            let mut found = None;
            for i in 0..count {
                let dict = CFArrayGetValueAtIndex(list, i) as CFDictionaryRef;
                if dict.is_null() {
                    continue;
                }
                // Normal application windows sit on layer 0.
                if dict_i64(dict, k_layer) != Some(0) {
                    continue;
                }
                let Some(wid) = dict_i64(dict, k_num).filter(|&v| v > 0) else {
                    continue;
                };
                let Some(pid) = dict_i64(dict, k_pid).filter(|&v| v > 0) else {
                    continue;
                };
                if let Some((px, py)) = point {
                    let bdict = CFDictionaryGetValue(dict, k_bounds.cast()) as CFDictionaryRef;
                    if bdict.is_null() {
                        continue;
                    }
                    let mut rc = CGRect::default();
                    if !CGRectMakeWithDictionaryRepresentation(bdict, &mut rc) {
                        continue;
                    }
                    let in_x = px >= rc.origin.x && px <= rc.origin.x + rc.size.width;
                    let in_y = py >= rc.origin.y && py <= rc.origin.y + rc.size.height;
                    if in_x && in_y {
                        found = Some((wid as u64, pid as u32));
                        break;
                    }
                } else {
                    found = Some((wid as u64, pid as u32));
                    break;
                }
            }

            if !k_layer.is_null() { CFRelease(k_layer.cast()); }
            if !k_num.is_null() { CFRelease(k_num.cast()); }
            if !k_pid.is_null() { CFRelease(k_pid.cast()); }
            if !k_bounds.is_null() { CFRelease(k_bounds.cast()); }
            CFRelease(list.cast());
            found
        }
    }

    pub fn window_at_point(x: i32, y: i32) -> Option<(u64, u32)> {
        query_windows(Some((x as f64, y as f64)))
    }

    pub fn foreground_window_info() -> Option<(u64, u32)> {
        query_windows(None)
    }
}
