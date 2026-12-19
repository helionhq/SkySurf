//! The two layered windows: the HUD pill and the click-through full-screen overlay.
//! Both live on the UI/shell thread and are fed premultiplied BGRA from `skysurf-ui`.

use crate::events::{ShellEvent, TextKeyEvent};
use crate::shell::{self, Ui};
use crate::util::{hwnd_from, hwnd_to_isize};
use anyhow::{bail, Result};
use skysurf_core::{BarPosition, HudState, MonitorInfo, OverlayState};
use skysurf_ui::{HitRegion, RenderedSurface, SkysurfRenderer};
use std::cell::{Cell, RefCell};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC, ScreenToClient,
    SelectObject, AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION,
    DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ,
};
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SetFocus, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, GetCursorPos, GetForegroundWindow, GetMessageTime, GetWindowLongPtrW,
    LoadCursorW, SetCursor, SetWindowLongPtrW, SetWindowPos, ShowWindow, GWL_EXSTYLE,
    HTTRANSPARENT, HWND_TOPMOST, IDC_ARROW, IDC_HAND, IDC_IBEAM, MA_ACTIVATE, MA_NOACTIVATE,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SW_HIDE, SW_SHOWNOACTIVATE, ULW_ALPHA, WM_CHAR,
    WM_LBUTTONDOWN, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCHITTEST, WM_SETCURSOR,
    WS_EX_NOACTIVATE,
};

const WM_MOUSELEAVE: u32 = 0x02A3;
const HUD_ENTER_MS: u64 = 180;
const HUD_EXIT_MS: u64 = 140;
const HUD_ENTER_SLIDE_PX: f32 = 8.0;
const HUD_EXIT_SLIDE_PX: f32 = 6.0;

// =============================================================================================
// Layered surface (cached 32-bpp DIB section) + UpdateLayeredWindow blit
// =============================================================================================

pub struct LayeredSurface {
    mem: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u8,
    width: i32,
    height: i32,
}

impl LayeredSurface {
    fn create(width: i32, height: i32) -> Result<Self> {
        unsafe {
            let screen = GetDC(HWND::default());
            let mem = CreateCompatibleDC(screen);
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width,
                    biHeight: -height,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
            let bitmap = CreateDIBSection(screen, &bmi, DIB_RGB_COLORS, &mut bits, None, 0);
            ReleaseDC(HWND::default(), screen);
            let bitmap = match bitmap {
                Ok(b) if !bits.is_null() => b,
                Ok(b) => {
                    let _ = DeleteObject(b);
                    let _ = DeleteDC(mem);
                    bail!("CreateDIBSection returned no bits");
                }
                Err(e) => {
                    let _ = DeleteDC(mem);
                    bail!("CreateDIBSection failed: {e}");
                }
            };
            let old = SelectObject(mem, bitmap);
            Ok(Self {
                mem,
                bitmap,
                old,
                bits: bits as *mut u8,
                width,
                height,
            })
        }
    }
}

impl Drop for LayeredSurface {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.mem, self.old);
            let _ = DeleteObject(self.bitmap);
            let _ = DeleteDC(self.mem);
        }
    }
}

/// Copies `surface` into the cached DIB (re-created on size change) and pushes it to the
/// layered window at screen position `(x, y)` with per-pixel alpha multiplied by `const_alpha`.
fn blit_alpha(
    hwnd: HWND,
    cache: &RefCell<Option<LayeredSurface>>,
    surface: &RenderedSurface,
    x: i32,
    y: i32,
    const_alpha: u8,
) -> Result<()> {
    let (w, h) = (surface.width as i32, surface.height as i32);
    if w <= 0 || h <= 0 || surface.bgra.len() < (w * h * 4) as usize {
        bail!("invalid rendered surface {}x{}", w, h);
    }
    let mut slot = cache.borrow_mut();
    if slot.as_ref().map(|s| (s.width, s.height)) != Some((w, h)) {
        *slot = None; // free the old DIB first (keeps peak memory low)
        *slot = Some(LayeredSurface::create(w, h)?);
    }
    let s = slot.as_ref().expect("surface just created");
    unsafe {
        std::ptr::copy_nonoverlapping(surface.bgra.as_ptr(), s.bits, (w * h * 4) as usize);
    }
    present_cached(hwnd, s, x, y, const_alpha)
}

fn blit(
    hwnd: HWND,
    cache: &RefCell<Option<LayeredSurface>>,
    surface: &RenderedSurface,
    x: i32,
    y: i32,
) -> Result<()> {
    blit_alpha(hwnd, cache, surface, x, y, 255)
}

fn present_cached(hwnd: HWND, s: &LayeredSurface, x: i32, y: i32, const_alpha: u8) -> Result<()> {
    unsafe {
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: const_alpha,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        windows::Win32::UI::WindowsAndMessaging::UpdateLayeredWindow(
            hwnd,
            HDC::default(),
            Some(&POINT { x, y }),
            Some(&SIZE {
                cx: s.width,
                cy: s.height,
            }),
            s.mem,
            Some(&POINT { x: 0, y: 0 }),
            COLORREF(0),
            Some(&blend),
            ULW_ALPHA,
        )?;
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum HudTransition {
    Hidden,
    Entering {
        started_ms: u64,
        from_alpha: f32,
    },
    Shown,
    Exiting {
        started_ms: u64,
        from_alpha: f32,
        base_x: i32,
        base_y: i32,
        position: BarPosition,
        dpi_scale: f32,
    },
}

fn ease_out_cubic(t: f32) -> f32 {
    let inv = 1.0 - t.clamp(0.0, 1.0);
    1.0 - inv * inv * inv
}

fn ease_in_cubic(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * t
}

fn keep_topmost(hwnd: HWND) {
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
}

// =============================================================================================
// HUD pill window
// =============================================================================================

type ConfirmHitSignature = (u64, Vec<(skysurf_core::HudHitAction, skysurf_core::RectF)>);

pub struct HudWindow {
    pub hwnd: HWND,
    surface: RefCell<Option<LayeredSurface>>,
    hits: RefCell<Vec<HitRegion>>,
    /// Confirmation prompt ID + button rectangles last presented, used to advance
    /// `hits_installed_ms` ONLY when the prompt or hit geometry changes (not on hover repaints).
    confirm_hit_signature: RefCell<Option<ConfirmHitSignature>>,
    /// `GetTickCount()` timestamp recorded when confirmation hit regions were installed, used
    /// to discard confirmation clicks whose `GetMessageTime()` predates (or ties) the render.
    hits_installed_ms: Cell<u32>,
    /// Current vertical scroll line offset and max range for tall wrapped confirmation cards.
    confirm_prompt_id: Cell<u64>,
    confirm_scroll_lines: Cell<usize>,
    confirm_max_scroll: Cell<usize>,
    confirm_wheel_accum: Cell<i32>,
    visible: Cell<bool>,
    text_mode: Cell<bool>,
    /// True once initial foreground focus has been acquired for the current text-input session;
    /// prevents stealing focus back if the user deliberately switches to another application.
    text_focus_acquired: Cell<bool>,
    prev_foreground: Cell<isize>,
    pending_high: Cell<u16>,
    transition: Cell<HudTransition>,
    last_alpha: Cell<f32>,
    last_pos: Cell<(i32, i32, BarPosition, f32)>,
    hovered: Cell<Option<skysurf_core::HudHitAction>>,
    tracking_mouse: Cell<bool>,
}

impl HudWindow {
    pub fn new(hwnd: HWND) -> Self {
        Self {
            hwnd,
            surface: RefCell::new(None),
            hits: RefCell::new(Vec::new()),
            confirm_hit_signature: RefCell::new(None),
            hits_installed_ms: Cell::new(0),
            confirm_prompt_id: Cell::new(0),
            confirm_scroll_lines: Cell::new(0),
            confirm_max_scroll: Cell::new(0),
            confirm_wheel_accum: Cell::new(0),
            visible: Cell::new(false),
            text_mode: Cell::new(false),
            text_focus_acquired: Cell::new(false),
            prev_foreground: Cell::new(0),
            pending_high: Cell::new(0),
            transition: Cell::new(HudTransition::Hidden),
            last_alpha: Cell::new(0.0),
            last_pos: Cell::new((0, 0, BarPosition::Top, 1.0)),
            hovered: Cell::new(None),
            tracking_mouse: Cell::new(false),
        }
    }

    pub fn is_visible(&self) -> bool {
        self.visible.get()
    }

    pub fn hovered_action(&self) -> Option<skysurf_core::HudHitAction> {
        self.hovered.get()
    }

    /// Renders the HUD pill with smooth hardware DWM entrance slide + alpha fade.
    /// Returns true while the entrance transition is still animating.
    pub fn render(
        &self,
        renderer: &SkysurfRenderer,
        state: &HudState,
        mon: &MonitorInfo,
        edge_margin_px: i32,
        now_ms: u64,
    ) -> bool {
        let prompt_id = if state.phase == skysurf_core::HudPhase::Confirming {
            state.confirm.as_ref().map(|c| c.prompt_id).unwrap_or(0)
        } else {
            0
        };
        if prompt_id == 0 || prompt_id != self.confirm_prompt_id.get() {
            self.confirm_prompt_id.set(prompt_id);
            self.confirm_scroll_lines.set(0);
            self.confirm_max_scroll.set(0);
            self.confirm_wheel_accum.set(0);
        }

        let dpi = mon.dpi_scale.max(0.5);
        let max_logical_w = ((mon.work_area.width as f32 / dpi) - 24.0).max(260.0);
        let max_logical_h = ((mon.work_area.height as f32 / dpi)
            - (edge_margin_px.max(0) as f32 + 24.0))
            .max(120.0);
        let out = renderer.render_hud_pill_with_bounds(
            state,
            mon.dpi_scale,
            max_logical_w,
            max_logical_h,
            self.confirm_scroll_lines.get(),
        );
        self.confirm_max_scroll.set(out.max_confirm_scroll);
        if self.confirm_scroll_lines.get() > out.max_confirm_scroll {
            self.confirm_scroll_lines.set(out.max_confirm_scroll);
        }
        let (w, h) = (out.surface.width as i32, out.surface.height as i32);
        if w <= 1 && h <= 1 {
            return self.animate_hide(now_ms);
        }
        // Start an interruptible entrance fade/slide whenever transitioning from Hidden or Exiting.
        let mut tr = self.transition.get();
        if matches!(tr, HudTransition::Hidden | HudTransition::Exiting { .. }) {
            tr = HudTransition::Entering {
                started_ms: now_ms,
                from_alpha: self.last_alpha.get().clamp(0.0, 1.0),
            };
            self.transition.set(tr);
        }

        let (alpha_f, slide_frac, still_animating) = match tr {
            HudTransition::Entering {
                started_ms,
                from_alpha,
            } => {
                let raw = (now_ms.saturating_sub(started_ms) as f32 / HUD_ENTER_MS as f32).min(1.0);
                let eased = ease_out_cubic(raw);
                let a = from_alpha + (1.0 - from_alpha) * eased;
                if raw >= 1.0 {
                    self.transition.set(HudTransition::Shown);
                    (1.0, 0.0, false)
                } else {
                    (a, 1.0 - eased, true)
                }
            }
            _ => (1.0, 0.0, false),
        };
        self.last_alpha.set(alpha_f);

        // The rendered surface includes a transparent shadow margin; anchor the visible pill
        // `edge_margin_px` from the work-area edge, clamped inside the selected monitor work area.
        let shadow = (skysurf_ui::HUD_SHADOW_MARGIN * mon.dpi_scale).round() as i32;
        let margin = (edge_margin_px.max(0) as f32 * mon.dpi_scale).round() as i32;
        let wa = mon.work_area;
        let centered_x = wa.x + (wa.width - w) / 2;
        let max_x = (wa.x + wa.width - w).max(wa.x);
        let base_x = centered_x.clamp(wa.x, max_x);
        let base_y_raw = match state.position {
            BarPosition::Top => wa.y + margin - shadow,
            BarPosition::Bottom => wa.y + wa.height - margin - h + shadow,
        };
        let min_y = wa.y - shadow;
        let max_y = (wa.y + wa.height - h + shadow).max(min_y);
        let base_y = base_y_raw.clamp(min_y, max_y);
        self.last_pos
            .set((base_x, base_y, state.position, mon.dpi_scale));

        let slide_px = (HUD_ENTER_SLIDE_PX * mon.dpi_scale * slide_frac).round() as i32;
        let y = match state.position {
            BarPosition::Top => base_y - slide_px,
            BarPosition::Bottom => base_y + slide_px,
        };
        let const_alpha = (alpha_f * 255.0).round().clamp(1.0, 255.0) as u8;
        if let Err(e) = blit_alpha(
            self.hwnd,
            &self.surface,
            &out.surface,
            base_x,
            y,
            const_alpha,
        ) {
            tracing::debug!("HUD blit failed: {e}");
            return false;
        }
        // Advance `hits_installed_ms` ONLY when the confirmation prompt identity or its
        // Allow/Cancel hit geometry actually changed so hover-only or scroll-only repaints
        // never drop a user's queued click on the same prompt.
        let confirm_sig = if state.phase == skysurf_core::HudPhase::Confirming {
            let rects: Vec<(skysurf_core::HudHitAction, skysurf_core::RectF)> = out
                .hit_regions
                .iter()
                .filter(|r| {
                    matches!(
                        r.action,
                        skysurf_core::HudHitAction::AllowConfirm(_)
                            | skysurf_core::HudHitAction::DenyConfirm(_)
                    )
                })
                .map(|r| (r.action, r.rect))
                .collect();
            Some((prompt_id, rects))
        } else {
            None
        };
        let confirm_changed = *self.confirm_hit_signature.borrow() != confirm_sig;
        if confirm_changed {
            *self.confirm_hit_signature.borrow_mut() = confirm_sig;
            self.hits_installed_ms.set(unsafe { GetTickCount() });
        }
        *self.hits.borrow_mut() = out.hit_regions;
        if !self.visible.get() {
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            }
            keep_topmost(self.hwnd);
            self.visible.set(true);
        }
        still_animating
    }

    /// Runs a smooth 140 ms DWM exit slide + fade using the cached DIB (zero re-rendering),
    /// then hides the window and frees its DIB buffer. Returns true while still fading out.
    pub fn animate_hide(&self, now_ms: u64) -> bool {
        if !self.visible.get() {
            self.hide();
            return false;
        }
        let tr = match self.transition.get() {
            HudTransition::Exiting { .. } => self.transition.get(),
            _ => {
                let (base_x, base_y, position, dpi_scale) = self.last_pos.get();
                let next = HudTransition::Exiting {
                    started_ms: now_ms,
                    from_alpha: self.last_alpha.get().clamp(0.05, 1.0),
                    base_x,
                    base_y,
                    position,
                    dpi_scale,
                };
                self.transition.set(next);
                self.hovered.set(None);
                self.hits.borrow_mut().clear();
                next
            }
        };

        if let HudTransition::Exiting {
            started_ms,
            from_alpha,
            base_x,
            base_y,
            position,
            dpi_scale,
        } = tr
        {
            let raw = (now_ms.saturating_sub(started_ms) as f32 / HUD_EXIT_MS as f32).min(1.0);
            if raw >= 1.0 {
                self.hide();
                return false;
            }
            let eased = ease_in_cubic(raw);
            let alpha_f = (from_alpha * (1.0 - eased)).max(0.0);
            self.last_alpha.set(alpha_f);
            let slide_px = (HUD_EXIT_SLIDE_PX * dpi_scale * eased).round() as i32;
            let y = match position {
                BarPosition::Top => base_y - slide_px,
                BarPosition::Bottom => base_y + slide_px,
            };
            let const_alpha = (alpha_f * 255.0).round().clamp(0.0, 255.0) as u8;
            if const_alpha == 0 {
                self.hide();
                return false;
            }
            let slot = self.surface.borrow();
            if let Some(s) = slot.as_ref() {
                if present_cached(self.hwnd, s, base_x, y, const_alpha).is_ok() {
                    return true;
                }
            }
        }
        self.hide();
        false
    }

    pub fn hide(&self) {
        if self.visible.get() {
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
            self.visible.set(false);
        }
        self.transition.set(HudTransition::Hidden);
        self.last_alpha.set(0.0);
        self.hovered.set(None);
        self.tracking_mouse.set(false);
        self.surface.borrow_mut().take();
        self.hits.borrow_mut().clear();
        *self.confirm_hit_signature.borrow_mut() = None;
        self.confirm_prompt_id.set(0);
        self.confirm_scroll_lines.set(0);
        self.confirm_max_scroll.set(0);
        self.confirm_wheel_accum.set(0);
    }

    /// Makes the HUD focusable (and focused) while typing; otherwise it never takes focus.
    /// Retries if initial foreground acquisition fails, but once focus is established for this
    /// typing session, deliberately switching to another application will NOT have focus stolen back.
    pub fn set_text_input(&self, on: bool) {
        if on {
            if self.text_focus_acquired.get() {
                return;
            }
            self.pending_high.set(0);
            unsafe {
                let ex = GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE);
                let na = WS_EX_NOACTIVATE.0 as isize;
                let fg = GetForegroundWindow();
                if fg != self.hwnd && self.prev_foreground.get() == 0 {
                    self.prev_foreground.set(hwnd_to_isize(fg));
                }
                SetWindowLongPtrW(self.hwnd, GWL_EXSTYLE, ex & !na);
                let focused = crate::os_actions::force_foreground(self.hwnd);
                let _ = SetFocus(self.hwnd);
                self.text_mode.set(true);
                self.text_focus_acquired.set(focused);
            }
        } else {
            if !self.text_mode.get()
                && !self.text_focus_acquired.get()
                && self.prev_foreground.get() == 0
            {
                return;
            }
            self.text_mode.set(false);
            self.text_focus_acquired.set(false);
            self.pending_high.set(0);
            unsafe {
                let ex = GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE);
                let na = WS_EX_NOACTIVATE.0 as isize;
                SetWindowLongPtrW(self.hwnd, GWL_EXSTYLE, ex | na);
                let prev = self.prev_foreground.replace(0);
                if GetForegroundWindow() == self.hwnd && prev != 0 {
                    let _ = crate::os_actions::force_foreground(hwnd_from(prev));
                }
            }
        }
    }

    fn hit_test(&self, x: f32, y: f32) -> Option<skysurf_core::HudHitAction> {
        self.hits
            .borrow()
            .iter()
            .find(|r| r.rect.contains(x, y))
            .map(|r| r.action)
    }

    fn on_char(&self, ui: &Ui, unit: u16) {
        let ev = match unit {
            0x08 => Some(TextKeyEvent::Backspace),
            0x0D | 0x0A => Some(TextKeyEvent::Submit),
            0x1B => Some(TextKeyEvent::Escape),
            0xD800..=0xDBFF => {
                self.pending_high.set(unit);
                None
            }
            0xDC00..=0xDFFF => {
                let hi = self.pending_high.replace(0);
                if hi == 0 {
                    None
                } else {
                    char::decode_utf16([hi, unit])
                        .next()
                        .and_then(|r| r.ok())
                        .map(TextKeyEvent::Char)
                }
            }
            u if u < 0x20 || u == 0x7F => None,
            u => char::from_u32(u as u32).map(TextKeyEvent::Char),
        };
        if let Some(ev) = ev {
            ui.shared.emit(ShellEvent::TextInputKey(ev));
        }
    }
}

fn lparam_point(lparam: LPARAM) -> (f32, f32) {
    let x = (lparam.0 & 0xFFFF) as u16 as i16 as f32;
    let y = ((lparam.0 >> 16) & 0xFFFF) as u16 as i16 as f32;
    (x, y)
}

pub unsafe extern "system" fn hud_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let Some(ui) = shell::current_ui() else {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    };
    let hud = &ui.hud;
    match msg {
        WM_MOUSEACTIVATE => LRESULT(if hud.text_mode.get() {
            MA_ACTIVATE
        } else {
            MA_NOACTIVATE
        } as isize),
        WM_MOUSEMOVE => {
            if !hud.tracking_mouse.get() {
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                let _ = TrackMouseEvent(&mut tme);
                hud.tracking_mouse.set(true);
            }
            let (x, y) = lparam_point(lparam);
            let next = hud.hit_test(x, y);
            if hud.hovered.get() != next {
                hud.hovered.set(next);
                ui.refresh();
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            hud.tracking_mouse.set(false);
            if hud.hovered.replace(None).is_some() {
                ui.refresh();
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let (x, y) = lparam_point(lparam);
            if let Some(action) = hud.hit_test(x, y) {
                let is_confirm = matches!(
                    action,
                    skysurf_core::HudHitAction::AllowConfirm(_)
                        | skysurf_core::HudHitAction::DenyConfirm(_)
                );
                let predates_render = is_confirm && {
                    let click_time = GetMessageTime() as u32;
                    let installed = hud.hits_installed_ms.get();
                    (click_time.wrapping_sub(installed) as i32) <= 0
                };
                if !predates_render {
                    ui.shared.emit(ShellEvent::HudHit(action));
                }
            } else if hud.text_mode.get() {
                let _ = SetFocus(hwnd);
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let max_scroll = hud.confirm_max_scroll.get();
            if max_scroll > 0 {
                let delta = ((wparam.0 >> 16) as u16) as i16 as i32;
                let accum = hud.confirm_wheel_accum.get().saturating_add(delta);
                let notches = -accum / 120;
                hud.confirm_wheel_accum.set(accum % 120);
                if notches != 0 {
                    let cur = hud.confirm_scroll_lines.get() as isize;
                    let next = (cur + notches as isize * 2).clamp(0, max_scroll as isize) as usize;
                    if next != hud.confirm_scroll_lines.get() {
                        hud.confirm_scroll_lines.set(next);
                        ui.refresh();
                    }
                }
            }
            LRESULT(0)
        }
        WM_SETCURSOR => {
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let _ = ScreenToClient(hwnd, &mut pt);
            let cursor_id = match hud.hit_test(pt.x as f32, pt.y as f32) {
                Some(skysurf_core::HudHitAction::OpenTextInput) => IDC_IBEAM,
                Some(_) => IDC_HAND,
                None => IDC_ARROW,
            };
            if let Ok(c) = LoadCursorW(None, cursor_id) {
                SetCursor(c);
            }
            LRESULT(1)
        }
        WM_CHAR if hud.text_mode.get() => {
            hud.on_char(&ui, wparam.0 as u16);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

// =============================================================================================
// Full-screen click-through overlay window
// =============================================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayStatus {
    Hidden,
    /// Visible but nothing is moving: no re-render needed, only slow expiry checks.
    Static,
    /// Cursor glide, ripples, drag trails or annotation fades in progress: ~30 FPS.
    Animating,
}

pub struct OverlayWindow {
    pub hwnd: HWND,
    surface: RefCell<Option<LayeredSurface>>,
    last: RefCell<Option<(OverlayState, skysurf_core::Rect)>>,
    visible: Cell<bool>,
}

const FADE_IN_MS: u64 = 450;
const FADE_OUT_MS: u64 = 800;

/// Drops finished ripples/trails and long-expired annotations so the state stays bounded.
pub fn prune_overlay(ov: &mut OverlayState, now: u64) {
    ov.ripples.retain(|r| now < r.created_at_ms + r.duration_ms);
    ov.drag_trails
        .retain(|t| now < t.created_at_ms + t.duration_ms);
    ov.annotations
        .retain(|a| a.duration_ms == 0 || now < a.created_at_ms + a.duration_ms + FADE_OUT_MS);
}

fn is_animating(ov: &OverlayState, now: u64) -> bool {
    let c = &ov.cursor;
    if c.visible && now < c.move_started_ms + c.move_duration_ms + 80 {
        return true;
    }
    if !ov.ripples.is_empty() || !ov.drag_trails.is_empty() {
        return true;
    }
    ov.annotations.iter().any(|a| {
        let age = now.saturating_sub(a.created_at_ms);
        a.kind == skysurf_core::AnnotationKind::Circle
            || age < FADE_IN_MS
            || (a.duration_ms > 0 && now + FADE_OUT_MS >= a.created_at_ms + a.duration_ms)
    })
}

impl OverlayWindow {
    pub fn new(hwnd: HWND) -> Self {
        Self {
            hwnd,
            surface: RefCell::new(None),
            last: RefCell::new(None),
            visible: Cell::new(false),
        }
    }

    pub fn is_visible(&self) -> bool {
        self.visible.get()
    }

    /// Renders only when needed; hides the window and frees the full-screen DIB when idle.
    pub fn refresh(
        &self,
        renderer: &SkysurfRenderer,
        snapshot: &OverlayState,
        mon: &MonitorInfo,
        now: u64,
    ) -> OverlayStatus {
        if !SkysurfRenderer::overlay_has_active_visuals(snapshot, now) {
            self.hide();
            return OverlayStatus::Hidden;
        }
        let animating = is_animating(snapshot, now);
        let mut normalized = snapshot.clone();
        normalized.tick_ms = 0;
        let changed = self
            .last
            .borrow()
            .as_ref()
            .map(|(s, b)| *s != normalized || *b != mon.bounds)
            .unwrap_or(true);
        if animating || changed || !self.visible.get() {
            let b = mon.bounds;
            let surface = renderer.render_overlay_canvas(
                snapshot,
                b.width.max(1) as u32,
                b.height.max(1) as u32,
                mon.dpi_scale,
            );
            if let Err(e) = blit(self.hwnd, &self.surface, &surface, b.x, b.y) {
                tracing::debug!("overlay blit failed: {e}");
                // Hide any stale frame and keep retries scheduled while visuals remain active.
                self.hide();
                return OverlayStatus::Animating;
            }
            *self.last.borrow_mut() = Some((normalized, b));
            if !self.visible.get() {
                unsafe {
                    let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                }
                keep_topmost(self.hwnd);
                self.visible.set(true);
            }
        }
        if animating {
            OverlayStatus::Animating
        } else {
            // UpdateLayeredWindow already copied the pixels into the window's redirection
            // surface, so the full-screen DIB is no longer needed while nothing moves.
            self.surface.borrow_mut().take();
            OverlayStatus::Static
        }
    }

    pub fn hide(&self) {
        if self.visible.get() {
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
            self.visible.set(false);
        }
        self.surface.borrow_mut().take();
        self.last.borrow_mut().take();
    }
}

pub unsafe extern "system" fn overlay_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
