#![cfg_attr(not(windows), allow(dead_code))]

use crate::capture::Rect;
use std::time::{Duration, Instant};

pub const KEYEVENTF_EXTENDEDKEY_FLAG: u32 = 0x0001;
pub const KEYEVENTF_KEYUP_FLAG: u32 = 0x0002;
pub const KEYEVENTF_SCANCODE_FLAG: u32 = 0x0008;

/// Resolved hardware scan code + extended-key prefix status (`0xE0` / `0xE1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanCodeSpec {
    pub scan_code: u16,
    pub extended: bool,
}

/// Parses the return value of Win32 `MapVirtualKeyW(vk, MAPVK_VK_TO_VSC_EX)`.
pub fn parse_vsc_ex(raw: u32) -> Option<ScanCodeSpec> {
    if raw == 0 {
        return None;
    }
    let scan_code = (raw & 0xFF) as u16;
    if scan_code == 0 {
        return None;
    }
    let prefix = (raw >> 8) & 0xFF;
    let extended = matches!(prefix, 0xE0 | 0xE1);
    Some(ScanCodeSpec {
        scan_code,
        extended,
    })
}

/// Builds the Win32 `KEYBDINPUT.dwFlags` bitmask for a hardware scan-code event.
pub fn key_event_flags(spec: ScanCodeSpec, key_up: bool) -> u32 {
    let mut flags = KEYEVENTF_SCANCODE_FLAG;
    if spec.extended {
        flags |= KEYEVENTF_EXTENDEDKEY_FLAG;
    }
    if key_up {
        flags |= KEYEVENTF_KEYUP_FLAG;
    }
    flags
}

/// Abstraction over hardware scan-code key press/release so `HeldKeyGuard` is unit-testable.
pub trait KeySender {
    fn send_key(&mut self, vk: u16, key_up: bool);
}

/// RAII guard guaranteeing that any held dodge key receives a matching `KEYEVENTF_KEYUP`
/// on Pause, Focus Loss, or thread exit.
pub struct HeldKeyGuard<S: KeySender> {
    sender: S,
    held_vk: Option<u16>,
}

impl<S: KeySender> HeldKeyGuard<S> {
    pub fn new(sender: S) -> Self {
        Self {
            sender,
            held_vk: None,
        }
    }

    pub fn press(&mut self, vk: u16) {
        if let Some(prev) = self.held_vk {
            if prev == vk {
                return;
            }
            self.sender.send_key(prev, true);
        }
        self.sender.send_key(vk, false);
        self.held_vk = Some(vk);
    }

    pub fn release(&mut self) {
        if let Some(vk) = self.held_vk.take() {
            self.sender.send_key(vk, true);
        }
    }

    #[cfg(test)]
    pub fn is_held(&self) -> bool {
        self.held_vk.is_some()
    }
}

impl<S: KeySender> Drop for HeldKeyGuard<S> {
    fn drop(&mut self) {
        self.release();
    }
}

/// Passive read result from XInput Slot 0 (`XInputGetState(0, ...)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum XInputPoll {
    Connected { a_pressed: bool },
    Disconnected,
}

/// Pure-Rust rising-edge XInput Slot 0 `'A'` monitor with `500 ms` disconnected backoff.
pub struct Slot0ClashMonitor {
    prev_a_pressed: bool,
    backoff_until: Option<Instant>,
}

impl Slot0ClashMonitor {
    pub const DISCONNECT_BACKOFF: Duration = Duration::from_millis(500);

    pub fn new() -> Self {
        Self {
            prev_a_pressed: false,
            backoff_until: None,
        }
    }

    /// Polls Slot 0 only when `enabled` (`armed && (ffx_focused || !require_ffx_focus) && clash_reset`).
    /// Returns `true` strictly on a `!prev_a && curr_a` rising edge.
    pub fn poll_with<F>(&mut self, now: Instant, enabled: bool, query_slot0: F) -> bool
    where
        F: FnOnce() -> XInputPoll,
    {
        if !enabled {
            self.prev_a_pressed = false;
            return false;
        }

        if let Some(until) = self.backoff_until
            && now < until
        {
            return false;
        }

        match query_slot0() {
            XInputPoll::Disconnected => {
                self.prev_a_pressed = false;
                self.backoff_until = Some(now + Self::DISCONNECT_BACKOFF);
                false
            }
            XInputPoll::Connected { a_pressed } => {
                self.backoff_until = None;
                let rising = !self.prev_a_pressed && a_pressed;
                self.prev_a_pressed = a_pressed;
                rising
            }
        }
    }
}

impl Default for Slot0ClashMonitor {
    fn default() -> Self {
        Self::new()
    }
}

/// Extracts the executable filename from a Windows or POSIX full path.
pub fn extract_exe_basename(path: &str) -> &str {
    path.rsplit(['\\', '/']).next().unwrap_or(path)
}

/// Returns true if a full executable path ends with `ffx.exe` (ASCII case-insensitive).
pub fn is_ffx_exe_path(path: &str) -> bool {
    extract_exe_basename(path).eq_ignore_ascii_case("ffx.exe")
}

/// Exact fallback title match if `OpenProcess` cannot query the foreground image name.
pub fn is_ffx_window_title(title: &str) -> bool {
    title.trim().eq_ignore_ascii_case("FINAL FANTASY X")
}

/// Snapshot of foreground window focus, background FFX presence, UIPI status, and capture geometry.
#[derive(Debug, Clone, Default)]
pub struct ForegroundInfo {
    pub ffx_focused: bool,
    pub ffx_running: bool,
    pub self_focused: bool,
    pub uipi_blocked: bool,
    pub active_window_label: String,
    pub capture_target: Option<CaptureTarget>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureTarget {
    pub client_rect: Rect,
    pub monitor_rect: Rect,
    pub monitor_handle: isize,
}

// ============================================================================
// Platform Win32 Input, XInput, Foreground/UIPI, & High-Res Timer Implementations
// ============================================================================

#[cfg(windows)]
mod platform {
    use super::*;
    use std::mem::size_of;
    use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, POINT, RECT};
    use windows::Win32::Graphics::Gdi::{
        ClientToScreen, GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY,
        MONITORINFO, MonitorFromPoint, MonitorFromWindow,
    };
    use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
    use windows::Win32::Security::{
        GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
    };
    use windows::Win32::System::Threading::{
        GetCurrentProcess, GetCurrentProcessId, OpenProcess, OpenProcessToken, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, MAPVK_VK_TO_VSC_EX,
        MapVirtualKeyW, SendInput, VIRTUAL_KEY,
    };
    use windows::Win32::UI::Input::XboxController::{
        XINPUT_GAMEPAD_A, XINPUT_STATE, XInputGetState,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetClientRect, GetForegroundWindow, GetWindowTextW, GetWindowThreadProcessId,
        IsIconic, IsWindowVisible, SW_RESTORE, SetForegroundWindow, ShowWindow,
    };
    use windows::core::{BOOL, PWSTR};

    pub struct Win32KeySender;

    impl KeySender for Win32KeySender {
        fn send_key(&mut self, vk: u16, key_up: bool) {
            unsafe {
                let raw_vsc = MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC_EX);
                let input = if let Some(spec) = parse_vsc_ex(raw_vsc) {
                    INPUT {
                        r#type: INPUT_KEYBOARD,
                        Anonymous: INPUT_0 {
                            ki: KEYBDINPUT {
                                wVk: VIRTUAL_KEY(0),
                                wScan: spec.scan_code,
                                dwFlags: KEYBD_EVENT_FLAGS(key_event_flags(spec, key_up)),
                                time: 0,
                                dwExtraInfo: 0,
                            },
                        },
                    }
                } else {
                    let flags = if key_up { KEYEVENTF_KEYUP_FLAG } else { 0 };
                    INPUT {
                        r#type: INPUT_KEYBOARD,
                        Anonymous: INPUT_0 {
                            ki: KEYBDINPUT {
                                wVk: VIRTUAL_KEY(vk),
                                wScan: 0,
                                dwFlags: KEYBD_EVENT_FLAGS(flags),
                                time: 0,
                                dwExtraInfo: 0,
                            },
                        },
                    }
                };
                let _ = SendInput(&[input], size_of::<INPUT>() as i32);
            }
        }
    }

    pub fn query_xinput_slot0() -> XInputPoll {
        unsafe {
            let mut state = XINPUT_STATE::default();
            let res = XInputGetState(0, &mut state);
            if res == 0 {
                let a_pressed = (state.Gamepad.wButtons.0 & XINPUT_GAMEPAD_A.0) != 0;
                XInputPoll::Connected { a_pressed }
            } else {
                XInputPoll::Disconnected
            }
        }
    }

    struct HandleGuard(HANDLE);

    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    fn is_process_handle_elevated(proc_handle: HANDLE) -> Option<bool> {
        unsafe {
            let mut token = HANDLE::default();
            OpenProcessToken(proc_handle, TOKEN_QUERY, &mut token).ok()?;
            let _token_guard = HandleGuard(token);

            let mut elevation = TOKEN_ELEVATION::default();
            let mut return_len = 0u32;
            GetTokenInformation(
                token,
                TokenElevation,
                Some(&mut elevation as *mut _ as *mut std::ffi::c_void),
                size_of::<TOKEN_ELEVATION>() as u32,
                &mut return_len,
            )
            .ok()?;

            Some(elevation.TokenIsElevated != 0)
        }
    }

    fn query_process_image_path(proc_handle: HANDLE) -> Option<String> {
        unsafe {
            let mut buf = [0u16; 1024];
            let mut len = buf.len() as u32;
            QueryFullProcessImageNameW(
                proc_handle,
                PROCESS_NAME_WIN32,
                PWSTR(buf.as_mut_ptr()),
                &mut len,
            )
            .ok()?;
            Some(String::from_utf16_lossy(&buf[..len as usize]))
        }
    }

    fn query_window_title(hwnd: HWND) -> String {
        unsafe {
            let mut buf = [0u16; 256];
            let len = GetWindowTextW(hwnd, &mut buf);
            if len > 0 {
                String::from_utf16_lossy(&buf[..len as usize])
            } else {
                String::new()
            }
        }
    }

    fn window_capture_target(hwnd: HWND) -> Option<CaptureTarget> {
        unsafe {
            let mut client = RECT::default();
            GetClientRect(hwnd, &mut client).ok()?;
            let mut top_left = POINT {
                x: client.left,
                y: client.top,
            };
            let mut bottom_right = POINT {
                x: client.right,
                y: client.bottom,
            };
            if !ClientToScreen(hwnd, &mut top_left).as_bool()
                || !ClientToScreen(hwnd, &mut bottom_right).as_bool()
            {
                return None;
            }
            let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            let mut info = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if !GetMonitorInfoW(hmon, &mut info).as_bool() {
                return None;
            }
            Some(CaptureTarget {
                client_rect: Rect::new(top_left.x, top_left.y, bottom_right.x, bottom_right.y),
                monitor_rect: Rect::new(
                    info.rcMonitor.left,
                    info.rcMonitor.top,
                    info.rcMonitor.right,
                    info.rcMonitor.bottom,
                ),
                monitor_handle: hmon.0 as isize,
            })
        }
    }

    pub fn primary_monitor_target() -> Option<CaptureTarget> {
        unsafe {
            let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
            let mut info = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if !GetMonitorInfoW(hmon, &mut info).as_bool() {
                return None;
            }
            let rect = Rect::new(
                info.rcMonitor.left,
                info.rcMonitor.top,
                info.rcMonitor.right,
                info.rcMonitor.bottom,
            );
            Some(CaptureTarget {
                client_rect: rect,
                monitor_rect: rect,
                monitor_handle: hmon.0 as isize,
            })
        }
    }

    const FFX_RUNNING_POLL_INTERVAL: Duration = Duration::from_millis(500);

    fn is_hwnd_ffx(hwnd: HWND) -> bool {
        unsafe {
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid != 0
                && let Ok(proc_handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)
            {
                let _guard = HandleGuard(proc_handle);
                if let Some(path) = query_process_image_path(proc_handle) {
                    return is_ffx_exe_path(&path);
                }
            }
            is_ffx_window_title(&query_window_title(hwnd))
        }
    }

    unsafe extern "system" fn enum_find_ffx_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        unsafe {
            if !IsWindowVisible(hwnd).as_bool() {
                return BOOL(1);
            }
            if is_hwnd_ffx(hwnd) {
                let out = lparam.0 as *mut HWND;
                if !out.is_null() {
                    *out = hwnd;
                }
                return BOOL(0);
            }
            BOOL(1)
        }
    }

    fn find_ffx_window() -> Option<HWND> {
        unsafe {
            let mut found = HWND::default();
            let _ = EnumWindows(
                Some(enum_find_ffx_proc),
                LPARAM(&mut found as *mut HWND as isize),
            );
            if found.0.is_null() { None } else { Some(found) }
        }
    }

    /// Restores (if minimized) and brings a visible `FFX.exe` window to the foreground.
    pub fn focus_ffx_window() -> bool {
        let Some(hwnd) = find_ffx_window() else {
            return false;
        };
        unsafe {
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            }
            SetForegroundWindow(hwnd).as_bool()
        }
    }

    struct CachedPidInfo {
        pid: u32,
        is_ffx: bool,
        uipi_blocked: bool,
        label: String,
    }

    pub struct ForegroundInspector {
        self_pid: u32,
        self_elevated: bool,
        cached: Option<CachedPidInfo>,
        last_running_check: Option<Instant>,
        cached_ffx_running: bool,
    }

    impl ForegroundInspector {
        pub fn new() -> Self {
            let self_pid = unsafe { GetCurrentProcessId() };
            let self_elevated =
                is_process_handle_elevated(unsafe { GetCurrentProcess() }).unwrap_or(false);
            Self {
                self_pid,
                self_elevated,
                cached: None,
                last_running_check: None,
                cached_ffx_running: false,
            }
        }

        fn poll_ffx_running(&mut self) -> bool {
            let due = self
                .last_running_check
                .map(|t| t.elapsed() >= FFX_RUNNING_POLL_INTERVAL)
                .unwrap_or(true);
            if due {
                self.cached_ffx_running = find_ffx_window().is_some();
                self.last_running_check = Some(Instant::now());
            }
            self.cached_ffx_running
        }

        pub fn inspect(&mut self) -> ForegroundInfo {
            unsafe {
                let hwnd = GetForegroundWindow();
                if hwnd.0.is_null() {
                    let ffx_running = self.poll_ffx_running();
                    return ForegroundInfo {
                        ffx_running,
                        ..ForegroundInfo::default()
                    };
                }

                let mut pid = 0u32;
                GetWindowThreadProcessId(hwnd, Some(&mut pid));
                let self_focused = pid == self.self_pid;

                let (is_ffx, uipi_blocked, active_window_label) = if let Some(c) = &self.cached
                    && c.pid == pid
                {
                    (c.is_ffx, c.uipi_blocked, c.label.clone())
                } else {
                    let (matched, elevated, label) = if pid != 0
                        && let Ok(proc_handle) =
                            OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)
                    {
                        let _guard = HandleGuard(proc_handle);
                        let (matched, label) = match query_process_image_path(proc_handle) {
                            Some(path) => (
                                is_ffx_exe_path(&path),
                                extract_exe_basename(&path).to_string(),
                            ),
                            None => {
                                let title = query_window_title(hwnd);
                                let matched = is_ffx_window_title(&title);
                                let label = if title.is_empty() {
                                    format!("PID {pid}")
                                } else {
                                    title
                                };
                                (matched, label)
                            }
                        };
                        let elevated = if matched {
                            is_process_handle_elevated(proc_handle).unwrap_or(false)
                        } else {
                            false
                        };
                        (matched, elevated, label)
                    } else {
                        let title = query_window_title(hwnd);
                        let matched = is_ffx_window_title(&title);
                        let label = if title.is_empty() {
                            format!("PID {pid}")
                        } else {
                            title
                        };
                        (matched, false, label)
                    };

                    let blocked = matched && elevated && !self.self_elevated;
                    self.cached = Some(CachedPidInfo {
                        pid,
                        is_ffx: matched,
                        uipi_blocked: blocked,
                        label: label.clone(),
                    });
                    (matched, blocked, label)
                };

                let ffx_running = if is_ffx {
                    self.cached_ffx_running = true;
                    self.last_running_check = Some(Instant::now());
                    true
                } else {
                    self.poll_ffx_running()
                };

                let capture_target = if is_ffx {
                    window_capture_target(hwnd)
                } else {
                    None
                };

                ForegroundInfo {
                    ffx_focused: is_ffx,
                    ffx_running,
                    self_focused,
                    uipi_blocked,
                    active_window_label,
                    capture_target,
                }
            }
        }
    }

    /// RAII wrapper managing `timeBeginPeriod(1)` while Armed and releasing via `timeEndPeriod(1)`.
    pub struct HighResTimerGuard {
        active: bool,
    }

    impl HighResTimerGuard {
        pub fn new() -> Self {
            Self { active: false }
        }

        pub fn set_active(&mut self, enable: bool) {
            if enable == self.active {
                return;
            }
            unsafe {
                if enable {
                    timeBeginPeriod(1);
                } else {
                    timeEndPeriod(1);
                }
            }
            self.active = enable;
        }
    }

    impl Drop for HighResTimerGuard {
        fn drop(&mut self) {
            self.set_active(false);
        }
    }
}

#[cfg(not(windows))]
mod platform {
    use super::*;

    pub struct Win32KeySender;

    impl KeySender for Win32KeySender {
        fn send_key(&mut self, _vk: u16, _key_up: bool) {}
    }

    pub fn query_xinput_slot0() -> XInputPoll {
        XInputPoll::Disconnected
    }

    pub fn primary_monitor_target() -> Option<CaptureTarget> {
        None
    }

    pub fn focus_ffx_window() -> bool {
        false
    }

    pub struct ForegroundInspector;

    impl ForegroundInspector {
        pub fn new() -> Self {
            Self
        }

        pub fn inspect(&mut self) -> ForegroundInfo {
            ForegroundInfo::default()
        }
    }

    pub struct HighResTimerGuard;

    impl HighResTimerGuard {
        pub fn new() -> Self {
            Self
        }

        pub fn set_active(&mut self, _enable: bool) {}
    }
}

pub use platform::{
    ForegroundInspector, HighResTimerGuard, Win32KeySender, focus_ffx_window,
    primary_monitor_target, query_xinput_slot0,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct MockKeySender {
        events: Vec<(u16, bool)>,
    }

    impl KeySender for MockKeySender {
        fn send_key(&mut self, vk: u16, key_up: bool) {
            self.events.push((vk, key_up));
        }
    }

    #[test]
    fn parse_vsc_ex_handles_standard_and_extended_keys() {
        // 'C' scan code 0x2E (non-extended)
        let c_spec = parse_vsc_ex(0x002E).unwrap();
        assert_eq!(c_spec.scan_code, 0x2E);
        assert!(!c_spec.extended);
        assert_eq!(key_event_flags(c_spec, false), KEYEVENTF_SCANCODE_FLAG);
        assert_eq!(
            key_event_flags(c_spec, true),
            KEYEVENTF_SCANCODE_FLAG | KEYEVENTF_KEYUP_FLAG
        );

        // Right Arrow / Up Arrow / Right Ctrl (0xE0 prefix -> extended!)
        let ext_spec = parse_vsc_ex(0xE048).unwrap();
        assert_eq!(ext_spec.scan_code, 0x48);
        assert!(ext_spec.extended);
        assert_eq!(
            key_event_flags(ext_spec, false),
            KEYEVENTF_SCANCODE_FLAG | KEYEVENTF_EXTENDEDKEY_FLAG
        );
        assert_eq!(
            key_event_flags(ext_spec, true),
            KEYEVENTF_SCANCODE_FLAG | KEYEVENTF_EXTENDEDKEY_FLAG | KEYEVENTF_KEYUP_FLAG
        );

        // 0xE1 prefix is also extended
        assert!(parse_vsc_ex(0xE11D).unwrap().extended);
        // Zero fails cleanly
        assert!(parse_vsc_ex(0).is_none());
    }

    #[test]
    fn held_key_guard_guarantees_keyup_on_drop() {
        let log = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));

        struct SharedMock(std::rc::Rc<std::cell::RefCell<Vec<(u16, bool)>>>);
        impl KeySender for SharedMock {
            fn send_key(&mut self, vk: u16, key_up: bool) {
                self.0.borrow_mut().push((vk, key_up));
            }
        }

        {
            let mut guard = HeldKeyGuard::new(SharedMock(log.clone()));
            guard.press(0x43);
            assert!(guard.is_held());
        } // dropped without explicit release()

        assert_eq!(*log.borrow(), vec![(0x43, false), (0x43, true)]);
    }

    #[test]
    fn slot0_monitor_rising_edge_and_500ms_disconnect_backoff() {
        let mut mon = Slot0ClashMonitor::new();
        let t0 = Instant::now();

        // Disabled -> never queries
        let mut calls = 0;
        assert!(!mon.poll_with(t0, false, || {
            calls += 1;
            XInputPoll::Connected { a_pressed: true }
        }));
        assert_eq!(calls, 0);

        // Disconnected -> backs off for 500 ms
        assert!(!mon.poll_with(t0, true, || {
            calls += 1;
            XInputPoll::Disconnected
        }));
        assert_eq!(calls, 1);

        // Within 500 ms backoff -> skips Win32 probe completely
        assert!(!mon.poll_with(t0 + Duration::from_millis(250), true, || {
            calls += 1;
            XInputPoll::Connected { a_pressed: true }
        }));
        assert_eq!(calls, 1);

        // At +500 ms -> probes again; rising edge triggers once
        assert!(mon.poll_with(t0 + Duration::from_millis(500), true, || {
            calls += 1;
            XInputPoll::Connected { a_pressed: true }
        }));
        assert_eq!(calls, 2);

        // Holding 'A' down -> does NOT re-trigger
        assert!(!mon.poll_with(t0 + Duration::from_millis(510), true, || {
            calls += 1;
            XInputPoll::Connected { a_pressed: true }
        }));
        assert_eq!(calls, 3);

        // Release then press again -> rising edge triggers again
        assert!(!mon.poll_with(t0 + Duration::from_millis(520), true, || {
            XInputPoll::Connected { a_pressed: false }
        }));
        assert!(mon.poll_with(t0 + Duration::from_millis(530), true, || {
            XInputPoll::Connected { a_pressed: true }
        }));
    }

    #[test]
    fn ffx_process_and_title_matching() {
        assert_eq!(
            extract_exe_basename(
                r"C:\Program Files (x86)\Steam\steamapps\common\FINAL FANTASY FFX&FFX-2 HD Remaster\FFX.exe"
            ),
            "FFX.exe"
        );
        assert_eq!(extract_exe_basename("notepad.exe"), "notepad.exe");
        assert!(is_ffx_exe_path(
            r"C:\Program Files (x86)\Steam\steamapps\common\FINAL FANTASY FFX&FFX-2 HD Remaster\FFX.exe"
        ));
        assert!(is_ffx_exe_path(r"D:\Games\ffx.EXE"));
        assert!(!is_ffx_exe_path(r"C:\Games\FFX-2.exe"));
        assert!(!is_ffx_exe_path(r"C:\Windows\notepad.exe"));
        assert!(is_ffx_window_title("FINAL FANTASY X"));
        assert!(is_ffx_window_title("  Final Fantasy X "));
        assert!(!is_ffx_window_title("FINAL FANTASY X-2"));
    }

    #[test]
    fn held_key_guard_switches_or_releases_cleanly() {
        let mut guard = HeldKeyGuard::new(MockKeySender::default());
        guard.press(0x43);
        guard.press(0x43); // idempotent
        guard.release();
        guard.release(); // idempotent
        assert_eq!(guard.sender.events, vec![(0x43, false), (0x43, true)]);
    }
}
