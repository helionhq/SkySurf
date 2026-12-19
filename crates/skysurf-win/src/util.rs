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

/// Returns true if the running Windows build supports true `WDA_EXCLUDEFROMCAPTURE`
/// (Windows 10 version 2004 / build 19041 or newer). On earlier Windows 10 builds,
/// `SetWindowDisplayAffinity(..., WDA_EXCLUDEFROMCAPTURE)` succeeds but behaves as
/// `WDA_MONITOR`, which turns screenshots black.
fn supports_true_capture_exclusion() -> bool {
    use std::sync::OnceLock;
    use windows::core::s;
    use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};

    #[repr(C)]
    struct RtlOsVersionInfoW {
        dw_os_version_info_size: u32,
        dw_major_version: u32,
        dw_minor_version: u32,
        dw_build_number: u32,
        dw_platform_id: u32,
        sz_csd_version: [u16; 128],
    }

    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| unsafe {
        let Ok(ntdll) = GetModuleHandleW(windows::core::w!("ntdll.dll")) else {
            return false;
        };
        let Some(proc_addr) = GetProcAddress(ntdll, s!("RtlGetVersion")) else {
            return false;
        };
        let rtl_get_version: extern "system" fn(*mut RtlOsVersionInfoW) -> i32 =
            std::mem::transmute(proc_addr);
        let mut info = RtlOsVersionInfoW {
            dw_os_version_info_size: std::mem::size_of::<RtlOsVersionInfoW>() as u32,
            dw_major_version: 0,
            dw_minor_version: 0,
            dw_build_number: 0,
            dw_platform_id: 0,
            sz_csd_version: [0; 128],
        };
        if rtl_get_version(&mut info) != 0 {
            return false;
        }
        info.dw_major_version > 10 || (info.dw_major_version == 10 && info.dw_build_number >= 19041)
    })
}

/// Excludes a window from screen capture. Uses `WDA_EXCLUDEFROMCAPTURE` only on Win10 2004+
/// (build >= 19041); on older builds optionally falls back to `WDA_MONITOR` (only when
/// `allow_monitor_fallback` is true) and returns `false` so the capture path switches to GDI
/// while Skysurf UI is visible.
pub fn exclude_from_capture(hwnd: HWND, allow_monitor_fallback: bool) -> bool {
    unsafe {
        if supports_true_capture_exclusion()
            && SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE).is_ok()
        {
            return true;
        }
        if allow_monitor_fallback {
            if let Err(e) = SetWindowDisplayAffinity(hwnd, WDA_MONITOR) {
                tracing::debug!("SetWindowDisplayAffinity(WDA_MONITOR) failed: {e}");
            } else {
                tracing::info!("WDA_EXCLUDEFROMCAPTURE unavailable; using WDA_MONITOR fallback");
            }
        } else {
            tracing::info!("WDA_EXCLUDEFROMCAPTURE unavailable on this Windows build; using GDI fallback while UI is visible");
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
