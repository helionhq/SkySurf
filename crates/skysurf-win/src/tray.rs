//! System tray icon + context menu, global hotkeys, double-Esc emergency-stop keyboard hook and
//! the "Run on Windows startup" registry toggle.

use crate::events::ShellEvent;
use crate::shell::{Ui, WM_APP_TRAY};
use crate::util::wide;
use anyhow::{bail, Result};
use skysurf_core::{now_epoch_ms, AgentMode, BarPosition, Config, HotkeySpec, HudPhase, TrayState};
use skysurf_ui::{RenderedSurface, SkysurfRenderer};
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tokio::sync::mpsc::UnboundedSender;
use windows::core::w;
use windows::Win32::Foundation::{
    BOOL, ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    CreateBitmap, CreateDIBSection, DeleteObject, GetDC, ReleaseDC, BITMAPINFO, BITMAPINFOHEADER,
    BI_RGB, DIB_RGB_COLORS,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT,
    MOD_SHIFT, MOD_WIN,
};
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CallNextHookEx, CheckMenuRadioItem, CreateIconIndirect, CreatePopupMenu,
    DestroyIcon, DestroyMenu, GetCursorPos, GetSystemMetrics, PostMessageW, SetForegroundWindow,
    SetWindowsHookExW, TrackPopupMenu, UnhookWindowsHookEx, HC_ACTION, HHOOK, HICON, HMENU,
    ICONINFO, KBDLLHOOKSTRUCT, LLKHF_INJECTED, MENU_ITEM_FLAGS, MF_BYCOMMAND, MF_CHECKED, MF_POPUP,
    MF_SEPARATOR, MF_STRING, SM_CXSMICON, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON,
    WH_KEYBOARD_LL, WM_KEYDOWN, WM_KEYUP, WM_NULL, WM_SYSKEYDOWN, WM_SYSKEYUP,
};

pub const HOTKEY_VOICE: i32 = 1;
pub const HOTKEY_TEXT: i32 = 2;
const TRAY_UID: u32 = 1;

const ID_OPEN_APP: u32 = 1000;
const ID_LISTEN: u32 = 1001;
const ID_TYPE: u32 = 1002;
const ID_MODE_DRIVE: u32 = 1010;
const ID_MODE_GUIDE: u32 = 1011;
const ID_MODE_DRY: u32 = 1012;
const ID_POS_TOP: u32 = 1020;
const ID_POS_BOTTOM: u32 = 1021;
const ID_CLEAR: u32 = 1030;
const ID_SETTINGS: u32 = 1040;
const ID_LOGS: u32 = 1041;
const ID_STARTUP: u32 = 1050;
const ID_QUIT: u32 = 1099;

// =============================================================================================
// Tray icon
// =============================================================================================

/// Converts a premultiplied BGRA surface into an `HICON` (straight alpha, as icons expect).
fn make_icon(surface: &RenderedSurface) -> Result<HICON> {
    let (w, h) = (surface.width as i32, surface.height as i32);
    if w <= 0 || h <= 0 || surface.bgra.len() < (w * h * 4) as usize {
        bail!("invalid tray icon surface");
    }
    unsafe {
        let screen = GetDC(HWND::default());
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let color = CreateDIBSection(screen, &bmi, DIB_RGB_COLORS, &mut bits, None, 0);
        ReleaseDC(HWND::default(), screen);
        let color = color?;
        if bits.is_null() {
            let _ = DeleteObject(color);
            bail!("CreateDIBSection returned no bits");
        }
        let dst = std::slice::from_raw_parts_mut(bits as *mut u8, (w * h * 4) as usize);
        for (d, s) in dst
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(surface.bgra.as_chunks::<4>().0)
        {
            let a = s[3] as u32;
            if a == 0 {
                d.copy_from_slice(&[0, 0, 0, 0]);
            } else {
                let un = |c: u8| ((c as u32 * 255 + a / 2) / a).min(255) as u8;
                d.copy_from_slice(&[un(s[0]), un(s[1]), un(s[2]), s[3]]);
            }
        }
        let mask_row = (w as usize).div_ceil(16) * 2;
        let mask_bits = vec![0u8; mask_row * h as usize];
        let mask = CreateBitmap(
            w,
            h,
            1,
            1,
            Some(mask_bits.as_ptr() as *const core::ffi::c_void),
        );
        let info = ICONINFO {
            fIcon: BOOL(1),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask,
            hbmColor: color,
        };
        let icon = CreateIconIndirect(&info);
        // CreateIconIndirect copies both bitmaps.
        let _ = DeleteObject(mask);
        let _ = DeleteObject(color);
        Ok(icon?)
    }
}

fn copy_tip(dst: &mut [u16], text: &str) {
    let units: Vec<u16> = text.encode_utf16().take(dst.len() - 1).collect();
    dst[..units.len()].copy_from_slice(&units);
    dst[units.len()] = 0;
}

pub struct Tray {
    ctrl: HWND,
    icon: Cell<isize>,
    state: Cell<Option<TrayState>>,
    added: Cell<bool>,
}

impl Tray {
    pub fn new(ctrl: HWND) -> Self {
        Self {
            ctrl,
            icon: Cell::new(0),
            state: Cell::new(None),
            added: Cell::new(false),
        }
    }

    /// Updates the tray icon for `state` (no-op when unchanged). Destroys the previous HICON.
    pub fn set_state(&self, renderer: &SkysurfRenderer, state: TrayState) {
        if self.state.get() == Some(state) && self.added.get() {
            return;
        }
        let size = unsafe { GetSystemMetrics(SM_CXSMICON) }.clamp(16, 64) as u32;
        let icon = match make_icon(&renderer.render_tray_icon(state, size)) {
            Ok(i) => i,
            Err(e) => {
                tracing::warn!("tray icon render failed: {e}");
                return;
            }
        };
        let tip = match state {
            TrayState::Idle => "Skysurf · Ready",
            TrayState::Listening => "Skysurf · Listening...",
            TrayState::Acting => "Skysurf · Working...",
            TrayState::Confirming => "Skysurf · Waiting for confirmation",
            TrayState::Error => "Skysurf · Error (see logs)",
        };
        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.ctrl,
            uID: TRAY_UID,
            uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
            uCallbackMessage: WM_APP_TRAY,
            hIcon: icon,
            ..Default::default()
        };
        copy_tip(&mut nid.szTip, tip);
        let ok = unsafe {
            if self.added.get() {
                if Shell_NotifyIconW(NIM_MODIFY, &nid).as_bool() {
                    true
                } else {
                    // Explorer may have restarted or dropped the entry; retry NIM_ADD.
                    Shell_NotifyIconW(NIM_ADD, &nid).as_bool()
                }
            } else {
                Shell_NotifyIconW(NIM_ADD, &nid).as_bool()
            }
        };
        if ok {
            self.added.set(true);
            let old = self.icon.replace(icon.0 as isize);
            if old != 0 {
                unsafe {
                    let _ = DestroyIcon(HICON(old as _));
                }
            }
            self.state.set(Some(state));
        } else {
            tracing::debug!("Shell_NotifyIconW failed (explorer not ready?); keeping prior state");
            unsafe {
                let _ = DestroyIcon(icon);
            }
        }
    }

    /// Re-adds the icon after Explorer restarts ("TaskbarCreated").
    pub fn readd(&self, renderer: &SkysurfRenderer) {
        self.added.set(false);
        let state = self.state.take().unwrap_or_default();
        self.set_state(renderer, state);
    }

    pub fn remove(&self) {
        if self.added.replace(false) {
            let nid = NOTIFYICONDATAW {
                cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: self.ctrl,
                uID: TRAY_UID,
                ..Default::default()
            };
            unsafe {
                let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
            }
        }
        let old = self.icon.replace(0);
        if old != 0 {
            unsafe {
                let _ = DestroyIcon(HICON(old as _));
            }
        }
    }

    /// Tray callback (`lParam` = mouse message in the classic notification protocol).
    pub fn on_callback(&self, ui: &Ui, lparam: LPARAM) {
        const WM_LBUTTONUP: u32 = 0x0202;
        const WM_LBUTTONDBLCLK: u32 = 0x0203;
        const WM_RBUTTONUP: u32 = 0x0205;
        const WM_CONTEXTMENU: u32 = 0x007B;
        match (lparam.0 & 0xFFFF) as u32 {
            WM_LBUTTONDBLCLK => ui.shared.emit(ShellEvent::TrayOpenApp),
            WM_LBUTTONUP => ui.shared.emit(ShellEvent::ToggleVoiceHotkey),
            WM_RBUTTONUP | WM_CONTEXTMENU => self.show_menu(ui),
            _ => {}
        }
    }

    fn show_menu(&self, ui: &Ui) {
        let (phase, mode) = {
            let h = ui.shared.hud.lock();
            (h.phase, h.mode)
        };
        let bar = ui.shared.config.read().hud.bar_position;
        let voice_hk = effective_voice_hotkey();
        let text_hk = effective_text_hotkey();
        let startup = is_startup_enabled();
        unsafe {
            let Ok(menu) = CreatePopupMenu() else { return };
            let mode_menu = CreatePopupMenu().unwrap_or_default();
            let pos_menu = CreatePopupMenu().unwrap_or_default();
            let add = |m: HMENU, flags: MENU_ITEM_FLAGS, id: usize, text: &str| {
                let t = wide(text);
                let _ = AppendMenuW(m, flags, id, t.pcwstr());
            };
            add(menu, MF_STRING, ID_OPEN_APP as usize, "Open Skysurf App");
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
            let active = phase != HudPhase::Hidden;
            let listen_base = if active { "Close Bar" } else { "Start Skysurf" };
            let listen_label = match voice_hk {
                Some(ref hk) => format!("{listen_base}\t{hk}"),
                None => listen_base.to_string(),
            };
            add(menu, MF_STRING, ID_LISTEN as usize, &listen_label);
            let type_label = match text_hk {
                Some(ref hk) => format!("Type Command...\t{hk}"),
                None => "Type Command...".to_string(),
            };
            add(menu, MF_STRING, ID_TYPE as usize, &type_label);
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);

            add(
                mode_menu,
                MF_STRING,
                ID_MODE_DRIVE as usize,
                "Drive (autonomous)",
            );
            add(
                mode_menu,
                MF_STRING,
                ID_MODE_GUIDE as usize,
                "Guide (show me)",
            );
            add(
                mode_menu,
                MF_STRING,
                ID_MODE_DRY as usize,
                "Dry Run (narrate only)",
            );
            let current_mode = match mode {
                AgentMode::Drive => ID_MODE_DRIVE,
                AgentMode::Guide => ID_MODE_GUIDE,
                AgentMode::DryRun => ID_MODE_DRY,
            };
            let _ = CheckMenuRadioItem(
                mode_menu,
                ID_MODE_DRIVE,
                ID_MODE_DRY,
                current_mode,
                MF_BYCOMMAND.0,
            );
            add(menu, MF_POPUP, mode_menu.0 as usize, "Mode");

            add(pos_menu, MF_STRING, ID_POS_TOP as usize, "Top");
            add(pos_menu, MF_STRING, ID_POS_BOTTOM as usize, "Bottom");
            let current_pos = if bar == BarPosition::Top {
                ID_POS_TOP
            } else {
                ID_POS_BOTTOM
            };
            let _ = CheckMenuRadioItem(
                pos_menu,
                ID_POS_TOP,
                ID_POS_BOTTOM,
                current_pos,
                MF_BYCOMMAND.0,
            );
            add(menu, MF_POPUP, pos_menu.0 as usize, "Bar Position");

            add(menu, MF_STRING, ID_CLEAR as usize, "Clear Annotations");
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
            add(menu, MF_STRING, ID_SETTINGS as usize, "Quick Settings...");
            add(menu, MF_STRING, ID_LOGS as usize, "Open Logs");
            add(
                menu,
                if startup {
                    MF_STRING | MF_CHECKED
                } else {
                    MF_STRING
                },
                ID_STARTUP as usize,
                "Run on Windows Startup",
            );
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
            add(menu, MF_STRING, ID_QUIT as usize, "Quit Skysurf");

            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            // Required so the menu closes when the user clicks elsewhere.
            let _ = SetForegroundWindow(self.ctrl);
            let cmd = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY,
                pt.x,
                pt.y,
                0,
                self.ctrl,
                None,
            )
            .0 as u32;
            let _ = PostMessageW(self.ctrl, WM_NULL, WPARAM(0), LPARAM(0));
            let _ = DestroyMenu(menu); // also destroys the attached submenus

            let ev = match cmd {
                ID_OPEN_APP => Some(ShellEvent::TrayOpenApp),
                ID_LISTEN => Some(ShellEvent::ToggleVoiceHotkey),
                ID_TYPE => Some(ShellEvent::TextInputHotkey),
                ID_MODE_DRIVE => Some(ShellEvent::TraySetMode(AgentMode::Drive)),
                ID_MODE_GUIDE => Some(ShellEvent::TraySetMode(AgentMode::Guide)),
                ID_MODE_DRY => Some(ShellEvent::TraySetMode(AgentMode::DryRun)),
                ID_POS_TOP => Some(ShellEvent::TraySetBarPosition(BarPosition::Top)),
                ID_POS_BOTTOM => Some(ShellEvent::TraySetBarPosition(BarPosition::Bottom)),
                ID_CLEAR => Some(ShellEvent::TrayClearAnnotations),
                ID_SETTINGS => Some(ShellEvent::TrayOpenSettings),
                ID_LOGS => Some(ShellEvent::TrayOpenLogs),
                ID_STARTUP => Some(ShellEvent::TrayToggleStartup(!startup)),
                ID_QUIT => Some(ShellEvent::TrayQuit),
                _ => None,
            };
            if let Some(ev) = ev {
                ui.shared.emit(ev);
            }
        }
    }
}

// =============================================================================================
// Global hotkeys
// =============================================================================================

fn modifiers(spec: &HotkeySpec) -> HOT_KEY_MODIFIERS {
    let mut m = MOD_NOREPEAT;
    if spec.ctrl {
        m |= MOD_CONTROL;
    }
    if spec.alt {
        m |= MOD_ALT;
    }
    if spec.shift {
        m |= MOD_SHIFT;
    }
    if spec.win {
        m |= MOD_WIN;
    }
    m
}

static EFFECTIVE_VOICE_HOTKEY: parking_lot::Mutex<Option<String>> = parking_lot::const_mutex(None);
static EFFECTIVE_TEXT_HOTKEY: parking_lot::Mutex<Option<String>> = parking_lot::const_mutex(None);

fn effective_voice_hotkey() -> Option<String> {
    EFFECTIVE_VOICE_HOTKEY.lock().clone()
}

fn effective_text_hotkey() -> Option<String> {
    EFFECTIVE_TEXT_HOTKEY.lock().clone()
}

fn same_hotkey_binding(a: &HotkeySpec, b: &HotkeySpec) -> bool {
    a.ctrl == b.ctrl
        && a.alt == b.alt
        && a.shift == b.shift
        && a.win == b.win
        && a.vk_code == b.vk_code
}

pub fn unregister_hotkeys(ctrl: HWND) {
    unsafe {
        let _ = UnregisterHotKey(ctrl, HOTKEY_VOICE);
        let _ = UnregisterHotKey(ctrl, HOTKEY_TEXT);
    }
    *EFFECTIVE_VOICE_HOTKEY.lock() = None;
    *EFFECTIVE_TEXT_HOTKEY.lock() = None;
}

/// (Re-)registers the voice and text hotkeys from `config`.
/// Order:
/// 1. Configured primary voice hotkey first (so if both bindings share a chord, primary voice wins).
/// 2. Configured text hotkey second (so no voice fallback can ever steal the text chord).
/// 3. Safe voice fallbacks only if the primary voice hotkey was already taken by another app.
pub fn register_hotkeys(ctrl: HWND, config: &Config) {
    unregister_hotkeys(ctrl);

    let voice_raw = config.hotkeys.voice_toggle.as_str();
    let text_raw = config.hotkeys.text_input.as_str();
    let parsed_voice = HotkeySpec::parse(voice_raw).ok();
    let parsed_text = HotkeySpec::parse(text_raw).ok();

    let mut voice_registered = false;
    if let Some(ref spec) = parsed_voice {
        unsafe {
            match RegisterHotKey(ctrl, HOTKEY_VOICE, modifiers(spec), spec.vk_code) {
                Ok(()) => {
                    tracing::info!("registered voice hotkey '{voice_raw}'");
                    *EFFECTIVE_VOICE_HOTKEY.lock() = Some(voice_raw.to_string());
                    voice_registered = true;
                }
                Err(e) => {
                    tracing::warn!("could not register voice hotkey '{voice_raw}': {e}");
                }
            }
        }
    } else {
        tracing::warn!("invalid voice hotkey '{voice_raw}'");
    }

    if let Some(ref spec) = parsed_text {
        if voice_registered
            && parsed_voice
                .as_ref()
                .is_some_and(|v| same_hotkey_binding(v, spec))
        {
            tracing::warn!(
                "text hotkey '{text_raw}' matches voice hotkey '{voice_raw}'; keeping primary voice binding"
            );
        } else {
            unsafe {
                if let Err(e) = RegisterHotKey(ctrl, HOTKEY_TEXT, modifiers(spec), spec.vk_code) {
                    tracing::warn!(
                        "could not register text hotkey '{text_raw}' (in use by another app?): {e}"
                    );
                } else {
                    *EFFECTIVE_TEXT_HOTKEY.lock() = Some(text_raw.to_string());
                    tracing::info!("registered text hotkey '{text_raw}'");
                }
            }
        }
    } else {
        tracing::warn!("invalid text hotkey '{text_raw}'");
    }

    if !voice_registered {
        for raw in ["Alt+Shift+Space", "Ctrl+Shift+Space"] {
            if let Ok(spec) = HotkeySpec::parse(raw) {
                // Never claim the user's configured text hotkey as a voice fallback.
                if parsed_text
                    .as_ref()
                    .is_some_and(|t| same_hotkey_binding(&spec, t))
                {
                    continue;
                }
                unsafe {
                    match RegisterHotKey(ctrl, HOTKEY_VOICE, modifiers(&spec), spec.vk_code) {
                        Ok(()) => {
                            tracing::warn!(
                                "primary hotkey '{voice_raw}' was busy; registered fallback '{raw}'"
                            );
                            *EFFECTIVE_VOICE_HOTKEY.lock() = Some(raw.to_string());
                            voice_registered = true;
                            break;
                        }
                        Err(e) => {
                            tracing::warn!("could not register voice fallback '{raw}': {e}");
                        }
                    }
                }
            }
        }
    }
    if !voice_registered {
        tracing::error!("failed to register any voice hotkey");
    }
}

// =============================================================================================
// Double-Esc emergency stop (WH_KEYBOARD_LL)
// =============================================================================================

static HOOK_TX: parking_lot::Mutex<Option<UnboundedSender<ShellEvent>>> =
    parking_lot::const_mutex(None);
static DOUBLE_ESC_MS: AtomicU64 = AtomicU64::new(400);
static LAST_ESC_MS: AtomicU64 = AtomicU64::new(0);
static ESC_HELD: AtomicBool = AtomicBool::new(false);

unsafe extern "system" fn keyboard_ll_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && lparam.0 != 0 {
        let kb = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
        // Ignore our own SendInput Esc presses.
        if kb.vkCode == 0x1B && (kb.flags.0 & LLKHF_INJECTED.0) == 0 {
            match wparam.0 as u32 {
                WM_KEYDOWN | WM_SYSKEYDOWN => {
                    if !ESC_HELD.swap(true, Ordering::Relaxed) {
                        let now = now_epoch_ms();
                        let last = LAST_ESC_MS.swap(now, Ordering::Relaxed);
                        if last != 0
                            && now.saturating_sub(last) <= DOUBLE_ESC_MS.load(Ordering::Relaxed)
                        {
                            LAST_ESC_MS.store(0, Ordering::Relaxed);
                            if let Some(tx) = HOOK_TX.lock().as_ref() {
                                let _ = tx.send(ShellEvent::EmergencyStop);
                            }
                        }
                    }
                }
                WM_KEYUP | WM_SYSKEYUP => ESC_HELD.store(false, Ordering::Relaxed),
                _ => {}
            }
        }
    }
    CallNextHookEx(HHOOK::default(), code, wparam, lparam)
}

pub fn set_double_esc_ms(ms: u64) {
    DOUBLE_ESC_MS.store(ms.clamp(150, 1500), Ordering::Relaxed);
}

/// Installs the low-level keyboard hook (only while the agent UI is active).
pub fn install_keyboard_hook(tx: UnboundedSender<ShellEvent>) -> isize {
    *HOOK_TX.lock() = Some(tx);
    LAST_ESC_MS.store(0, Ordering::Relaxed);
    ESC_HELD.store(false, Ordering::Relaxed);
    unsafe {
        let hmod = GetModuleHandleW(None).unwrap_or_default();
        match SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_ll_proc), HINSTANCE(hmod.0), 0) {
            Ok(h) => h.0 as isize,
            Err(e) => {
                tracing::warn!("SetWindowsHookExW(WH_KEYBOARD_LL) failed: {e}");
                0
            }
        }
    }
}

pub fn uninstall_keyboard_hook(hook: isize) {
    if hook != 0 {
        unsafe {
            let _ = UnhookWindowsHookEx(HHOOK(hook as _));
        }
    }
    HOOK_TX.lock().take();
}

// =============================================================================================
// Run on Windows startup (HKCU\...\Run)
// =============================================================================================

const RUN_KEY: windows::core::PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const RUN_VALUE: windows::core::PCWSTR = w!("Skysurf");

struct RegKey(HKEY);

impl Drop for RegKey {
    fn drop(&mut self) {
        unsafe {
            let _ = RegCloseKey(self.0);
        }
    }
}

fn open_run_key(access: windows::Win32::System::Registry::REG_SAM_FLAGS) -> Option<RegKey> {
    let mut hkey = HKEY::default();
    let st = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, RUN_KEY, 0, access, &mut hkey) };
    (st == ERROR_SUCCESS).then_some(RegKey(hkey))
}

pub fn set_startup_enabled(enabled: bool) -> Result<()> {
    let Some(key) = open_run_key(KEY_SET_VALUE | KEY_QUERY_VALUE) else {
        bail!("cannot open HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Run");
    };
    unsafe {
        if enabled {
            let exe = std::env::current_exe()?;
            let value = format!("\"{}\"", exe.display());
            let units: Vec<u16> = value.encode_utf16().chain(std::iter::once(0)).collect();
            let bytes = std::slice::from_raw_parts(units.as_ptr() as *const u8, units.len() * 2);
            let st = RegSetValueExW(key.0, RUN_VALUE, 0, REG_SZ, Some(bytes));
            if st != ERROR_SUCCESS {
                bail!("RegSetValueExW failed ({})", st.0);
            }
        } else {
            let st = RegDeleteValueW(key.0, RUN_VALUE);
            if st != ERROR_SUCCESS && st != ERROR_FILE_NOT_FOUND {
                bail!("RegDeleteValueW failed ({})", st.0);
            }
        }
    }
    Ok(())
}

pub fn is_startup_enabled() -> bool {
    let Some(key) = open_run_key(KEY_QUERY_VALUE) else {
        return false;
    };
    unsafe { RegQueryValueExW(key.0, RUN_VALUE, None, None, None, None) == ERROR_SUCCESS }
}
