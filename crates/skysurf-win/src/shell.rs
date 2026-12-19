//! The UI/shell thread: hidden control window (tray owner, hotkeys, timer), the HUD and overlay
//! layered windows, and the Win32 message loop.
//!
//! Idle cost is zero: the animation timer only runs while the HUD is visible or the overlay is
//! animating; with nothing on screen the timer is killed, both windows are hidden, their DIBs
//! are freed and the thread sleeps in `GetMessageW`.

use crate::backend::Shared;
use crate::events::ShellEvent;
use crate::overlay::{self, HudWindow, OverlayStatus, OverlayWindow};
use crate::settings_dlg;
use crate::tray::{self, Tray};
use crate::util::{exclude_from_capture, hwnd_to_isize, mono_ms};
use anyhow::{bail, Context, Result};
use skysurf_core::{now_epoch_ms, HudPhase, MonitorInfo};
use skysurf_ui::SkysurfRenderer;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    IsDialogMessageW, KillTimer, LoadCursorW, PostQuitMessage, RegisterClassExW,
    RegisterWindowMessageW, SetTimer, TranslateMessage, HMENU, IDC_ARROW, MSG, WINDOW_EX_STYLE,
    WM_APP, WM_DISPLAYCHANGE, WM_DPICHANGED, WM_HOTKEY, WM_SETTINGCHANGE, WM_TIMER, WNDCLASSEXW,
    WNDPROC, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
    WS_POPUP,
};

pub const WM_APP_HUD: u32 = WM_APP + 1;
pub const WM_APP_OVERLAY: u32 = WM_APP + 2;
pub const WM_APP_CONFIG: u32 = WM_APP + 3;
pub const WM_APP_SETTINGS: u32 = WM_APP + 4;
pub const WM_APP_QUIT: u32 = WM_APP + 5;
pub const WM_APP_TRAY: u32 = WM_APP + 6;

const TIMER_ID: usize = 1;
const FRAME_MS: u32 = 16; // ~60 FPS while shimmering, fading, gliding, or blinking
const WATCH_MS: u32 = 250; // static overlay content: only expiry checks

const CTRL_CLASS: PCWSTR = w!("SkysurfShellControl");
const HUD_CLASS: PCWSTR = w!("SkysurfHudPill");
const OVERLAY_CLASS: PCWSTR = w!("SkysurfOverlay");

/// UI-thread state (never leaves the shell thread).
pub struct Ui {
    pub shared: Arc<Shared>,
    pub hinstance: HINSTANCE,
    pub ctrl: HWND,
    pub hud: HudWindow,
    pub overlay: OverlayWindow,
    pub tray: Tray,
    pub renderer: SkysurfRenderer,
    timer_interval: Cell<u32>,
    kb_hook: Cell<isize>,
    taskbar_created: u32,
    monitor_cache: RefCell<Option<(isize, Instant, MonitorInfo)>>,
}

thread_local! {
    static UI: RefCell<Option<Rc<Ui>>> = const { RefCell::new(None) };
}

pub fn current_ui() -> Option<Rc<Ui>> {
    UI.with(|u| u.borrow().clone())
}

impl Ui {
    /// Monitor that HUD/overlay attach to (cached by HMONITOR for 1 s; invalidated on display changes).
    fn monitor(&self) -> MonitorInfo {
        let (hmon, _) = self.shared.coord_monitor();
        if let Some((cached_hmon, t, m)) = self.monitor_cache.borrow().as_ref() {
            if *cached_hmon == hmon && t.elapsed().as_millis() < 1000 {
                return m.clone();
            }
        }
        let info = crate::capture::monitor_info(hmon);
        *self.monitor_cache.borrow_mut() = Some((hmon, Instant::now(), info.clone()));
        info
    }

    fn invalidate_monitor(&self) {
        self.monitor_cache.borrow_mut().take();
    }

    fn set_timer(&self, interval: u32) {
        if self.timer_interval.get() == interval {
            return;
        }
        unsafe {
            if interval == 0 {
                let _ = KillTimer(self.ctrl, TIMER_ID);
                self.timer_interval.set(0);
            } else if SetTimer(self.ctrl, TIMER_ID, interval, None) != 0 {
                self.timer_interval.set(interval);
            } else {
                tracing::warn!("SetTimer({interval}ms) failed; retaining previous cadence");
            }
        }
    }

    fn set_keyboard_hook(&self, on: bool) {
        let cur = self.kb_hook.get();
        if on && cur == 0 {
            self.kb_hook
                .set(tray::install_keyboard_hook(self.shared.events.clone()));
        } else if !on && cur != 0 {
            tray::uninstall_keyboard_hook(cur);
            self.kb_hook.set(0);
        }
    }

    /// Re-renders whatever is visible and picks the next timer cadence (or stops it).
    pub fn refresh(&self) {
        let now = now_epoch_ms();
        let now_mono = mono_ms();
        let mon = self.monitor();

        let mut hud_state = self.shared.hud.lock().clone();
        let margin = self.shared.config.read().hud.edge_margin_px;
        let hud_requested = hud_state.phase != HudPhase::Hidden;
        let hud_transitioning = if hud_requested {
            hud_state.tick_ms = now_mono;
            hud_state.hovered = self.hud.hovered_action();
            self.hud
                .render(&self.renderer, &hud_state, &mon, margin, now_mono)
        } else {
            self.hud.animate_hide(now_mono)
        };
        let hud_visible = self.hud.is_visible();
        let want_text = hud_requested
            && hud_state.phase != HudPhase::Confirming
            && (hud_state.phase == HudPhase::TextInput || hud_state.text_focused);
        self.hud.set_text_input(want_text);
        self.tray.set_state(&self.renderer, hud_state.tray_state());
        // Emergency double-Esc hook only while the agent UI is up (no global hook when idle).
        self.set_keyboard_hook(hud_requested);

        let snapshot = {
            let mut ov = self.shared.overlay.lock();
            overlay::prune_overlay(&mut ov, now);
            ov.tick_ms = now;
            ov.clone()
        };
        let status = self.overlay.refresh(&self.renderer, &snapshot, &mon, now);
        self.shared
            .own_ui_visible
            .store(hud_visible || self.overlay.is_visible(), Ordering::Release);

        let hud_animating =
            hud_transitioning || (hud_requested && SkysurfRenderer::hud_is_animating(&hud_state));
        let interval = if hud_animating || status == OverlayStatus::Animating {
            FRAME_MS
        } else if status == OverlayStatus::Static {
            WATCH_MS
        } else {
            0
        };
        self.set_timer(interval);
    }

    fn apply_config(&self) {
        let cfg = self.shared.config.read().clone();
        tray::register_hotkeys(self.ctrl, &cfg);
        tray::set_double_esc_ms(cfg.hotkeys.emergency_double_esc_ms);
        self.invalidate_monitor();
        self.refresh();
    }

    fn shutdown(&self) {
        self.set_timer(0);
        self.set_keyboard_hook(false);
        tray::unregister_hotkeys(self.ctrl);
        self.tray.remove();
        self.hud.set_text_input(false);
        self.hud.hide();
        self.overlay.hide();
        self.shared.own_ui_visible.store(false, Ordering::Release);
    }
}

unsafe extern "system" fn ctrl_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let Some(ui) = current_ui() else {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    };
    match msg {
        WM_APP_HUD => {
            ui.shared.hud_dirty.store(false, Ordering::Release);
            ui.refresh();
        }
        WM_APP_OVERLAY => {
            ui.shared.overlay_dirty.store(false, Ordering::Release);
            ui.refresh();
        }
        WM_APP_CONFIG => ui.apply_config(),
        WM_APP_SETTINGS => {
            let pending = ui.shared.pending_settings.lock().take();
            if let Some((cfg, path)) = pending {
                settings_dlg::open(&ui, cfg, path);
            }
        }
        WM_APP_QUIT => PostQuitMessage(0),
        WM_APP_TRAY => ui.tray.on_callback(&ui, lparam),
        WM_HOTKEY => match wparam.0 as i32 {
            tray::HOTKEY_VOICE => ui.shared.emit(ShellEvent::ToggleVoiceHotkey),
            tray::HOTKEY_TEXT => ui.shared.emit(ShellEvent::TextInputHotkey),
            _ => {}
        },
        WM_TIMER if wparam.0 == TIMER_ID => ui.refresh(),
        WM_DISPLAYCHANGE | WM_SETTINGCHANGE | WM_DPICHANGED => {
            ui.shared.active_monitor.lock().take();
            ui.shared.active_capture_bounds.lock().take();
            ui.shared.capture.notify_display_change();
            ui.invalidate_monitor();
            ui.refresh();
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }
        m if m == ui.taskbar_created && m != 0 => ui.tray.readd(&ui.renderer),
        _ => return DefWindowProcW(hwnd, msg, wparam, lparam),
    }
    LRESULT(0)
}

fn register_class(hinst: HINSTANCE, name: PCWSTR, proc_: WNDPROC) {
    unsafe {
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: proc_,
            hInstance: hinst,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: name,
            ..Default::default()
        };
        // Fails harmlessly if already registered by a previous shell loop.
        RegisterClassExW(&wc);
    }
}

fn create_popup(
    hinst: HINSTANCE,
    class: PCWSTR,
    title: PCWSTR,
    ex: WINDOW_EX_STYLE,
) -> Result<HWND> {
    unsafe {
        CreateWindowExW(
            ex,
            class,
            title,
            WS_POPUP,
            0,
            0,
            1,
            1,
            HWND::default(),
            HMENU::default(),
            hinst,
            None,
        )
        .context("CreateWindowExW failed")
    }
}

/// Runs the shell on the calling thread until `request_quit`.
pub fn run(shared: Arc<Shared>) -> Result<()> {
    if shared.quit_requested.load(Ordering::Acquire) {
        return Ok(());
    }
    if shared.ctrl_hwnd.load(Ordering::Acquire) != 0 || current_ui().is_some() {
        bail!("Skysurf shell loop is already running");
    }
    unsafe {
        let hinst = HINSTANCE(GetModuleHandleW(None).context("GetModuleHandleW failed")?.0);
        register_class(hinst, CTRL_CLASS, Some(ctrl_wndproc));
        register_class(hinst, HUD_CLASS, Some(overlay::hud_wndproc));
        register_class(hinst, OVERLAY_CLASS, Some(overlay::overlay_wndproc));
        settings_dlg::register_class(hinst);

        // Cleanup guard so partially-created popup windows are destroyed if a later
        // startup creation fails before the shell takes ownership.
        struct PopupGuard(Option<HWND>);
        impl PopupGuard {
            fn disarm(&mut self) -> HWND {
                self.0.take().unwrap_or_default()
            }
        }
        impl Drop for PopupGuard {
            fn drop(&mut self) {
                if let Some(h) = self.0.take() {
                    unsafe {
                        let _ = DestroyWindow(h);
                    }
                }
            }
        }

        let mut ctrl_guard = PopupGuard(Some(create_popup(
            hinst,
            CTRL_CLASS,
            w!("Skysurf"),
            WS_EX_TOOLWINDOW,
        )?));
        let mut hud_guard = PopupGuard(Some(create_popup(
            hinst,
            HUD_CLASS,
            w!("Skysurf HUD"),
            WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
        )?));
        let mut ov_guard = PopupGuard(Some(create_popup(
            hinst,
            OVERLAY_CLASS,
            w!("Skysurf Overlay"),
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
        )?));
        let ctrl = ctrl_guard.disarm();
        let hud_hwnd = hud_guard.disarm();
        let ov_hwnd = ov_guard.disarm();
        // HUD may fall back to WDA_MONITOR (a black pill in captures). The full-screen overlay
        // must not: WDA_MONITOR would black out entire screenshots. Without true exclusion the
        // capture path switches to GDI (which never sees layered windows) while our UI shows.
        let hud_excluded = exclude_from_capture(hud_hwnd, true);
        let ov_excluded = exclude_from_capture(ov_hwnd, false);
        shared
            .capture
            .set_own_ui_excluded(hud_excluded && ov_excluded);

        let ui = Rc::new(Ui {
            shared: shared.clone(),
            hinstance: hinst,
            ctrl,
            hud: HudWindow::new(hud_hwnd),
            overlay: OverlayWindow::new(ov_hwnd),
            tray: Tray::new(ctrl),
            renderer: SkysurfRenderer::new(),
            timer_interval: Cell::new(0),
            kb_hook: Cell::new(0),
            taskbar_created: RegisterWindowMessageW(w!("TaskbarCreated")),
            monitor_cache: RefCell::new(None),
        });
        UI.with(|u| *u.borrow_mut() = Some(ui.clone()));
        shared
            .ctrl_hwnd
            .store(hwnd_to_isize(ctrl), Ordering::Release);

        let cfg = shared.config.read().clone();
        tray::register_hotkeys(ctrl, &cfg);
        tray::set_double_esc_ms(cfg.hotkeys.emergency_double_esc_ms);
        shared.hud_dirty.store(false, Ordering::Release);
        shared.overlay_dirty.store(false, Ordering::Release);
        ui.refresh();
        tracing::info!(
            "Skysurf shell running (capture exclusion: {})",
            if hud_excluded && ov_excluded {
                "WDA_EXCLUDEFROMCAPTURE"
            } else {
                "fallback"
            }
        );
        if shared.quit_requested.load(Ordering::Acquire) {
            PostQuitMessage(0);
        }

        let mut msg = MSG::default();
        loop {
            let r = GetMessageW(&mut msg, HWND::default(), 0, 0);
            if r.0 <= 0 {
                break; // WM_QUIT (0) or error (-1)
            }
            if let Some(dlg) = settings_dlg::current_hwnd() {
                if IsDialogMessageW(dlg, &msg).as_bool() {
                    continue;
                }
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        shared.ctrl_hwnd.store(0, Ordering::Release);
        ui.shutdown();
        if let Some(dlg) = settings_dlg::current_hwnd() {
            let _ = DestroyWindow(dlg);
        }
        let _ = DestroyWindow(hud_hwnd);
        let _ = DestroyWindow(ov_hwnd);
        let _ = DestroyWindow(ctrl);
        UI.with(|u| u.borrow_mut().take());
        tracing::info!("Skysurf shell stopped");
    }
    Ok(())
}
