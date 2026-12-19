//! Small Win32 helpers shared by the native modules.

use windows::core::PCWSTR;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::UI::WindowsAndMessaging::{
    SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE, WDA_MONITOR,
};

/// NUL-terminated UTF-16 string that keeps its buffer alive while a `PCWSTR` is in use.
pub struct WideString(Vec<u16>);

impl WideString {
    pub fn new(s: &str) -> Self {
        Self(s.encode_utf16().chain(std::iter::once(0)).collect())
    }
    pub fn pcwstr(&self) -> PCWSTR {
        PCWSTR(self.0.as_ptr())
    }
}

pub fn wide(s: &str) -> WideString {
    WideString::new(s)
}

pub fn from_wide(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

/// HWNDs are raw pointers (`!Send`); we pass them between threads as `isize`.
pub fn hwnd_to_isize(h: HWND) -> isize {
    h.0 as isize
}

pub fn hwnd_from(v: isize) -> HWND {
    HWND(v as _)
}

pub fn hmonitor_to_isize(h: HMONITOR) -> isize {
    h.0 as isize
}

pub fn hmonitor_from(v: isize) -> HMONITOR {
    HMONITOR(v as _)
}

/// Excludes a window from screen capture. Uses `WDA_EXCLUDEFROMCAPTURE` (Win10 2004+) and
/// optionally falls back to `WDA_MONITOR` (shows black in captures) on older builds.
/// Returns `true` only when true exclusion is active.
pub fn exclude_from_capture(hwnd: HWND, allow_monitor_fallback: bool) -> bool {
    unsafe {
        if SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE).is_ok() {
            return true;
        }
        if allow_monitor_fallback {
            if let Err(e) = SetWindowDisplayAffinity(hwnd, WDA_MONITOR) {
                tracing::debug!("SetWindowDisplayAffinity(WDA_MONITOR) failed: {e}");
            } else {
                tracing::info!("WDA_EXCLUDEFROMCAPTURE unavailable; using WDA_MONITOR fallback");
            }
        } else {
            tracing::info!("WDA_EXCLUDEFROMCAPTURE unavailable on this Windows build");
        }
        false
    }
}

/// Monotonic milliseconds since the first call (for animation ticks).
pub fn mono_ms() -> u64 {
    use std::sync::OnceLock;
    use std::time::Instant;
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}
