//! `WinPlatformBackend`: the native `PlatformBackend` implementation and the thread-safe state
//! shared with the UI/shell thread.

use crate::audio::{self, MicCaptureGuard};
use crate::capture::{self, CaptureParams, CaptureWorker};
use crate::events::ShellEvent;
use crate::input;
use crate::os_actions;
use crate::shell;
use crate::tray;
use crate::uia::UiaWorker;
use crate::util::hwnd_from;
use anyhow::{anyhow, bail, Result};
use async_trait::async_trait;
use parking_lot::{Mutex, RwLock};
use skysurf_core::{
    now_epoch_ms, Annotation, ClickRipple, CommandOutput, Config, CoordMapper, DragTrail, HudPhase,
    HudState, MediaCommand, MonitorInfo, MouseButton, OverlayState, PlatformBackend, Rect,
    ScreenFrame, UiElement, WindowCommand, WindowInfo,
};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicIsize, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

const NO_POS: i64 = i64::MIN;

fn pack(x: i32, y: i32) -> i64 {
    ((x as i64) << 32) | (y as u32 as i64)
}

fn unpack(v: i64) -> (i32, i32) {
    ((v >> 32) as i32, v as i32)
}

/// Synchronized coordinate context shared between display-change invalidation and capture commits.
#[derive(Default)]
pub(crate) struct CoordContext {
    pub display_epoch: u64,
    pub active_monitor: Option<(isize, Rect)>,
    pub active_capture_bounds: Option<Rect>,
    pub last_capture_epoch: u64,
}

/// State shared between async callers (agent) and the UI/shell thread.
pub(crate) struct Shared {
    pub config: RwLock<Config>,
    pub events: UnboundedSender<ShellEvent>,
    pub hud: Mutex<HudState>,
    /// Highest NON-ZERO `HudState::revision` accepted so far (only touched while holding `hud`),
    /// so an unversioned revision-0 publish can never reset stale-revision rejection.
    hud_max_revision: AtomicU64,
    pub overlay: Mutex<OverlayState>,
    /// Control window of the running shell loop (0 when not running).
    pub ctrl_hwnd: AtomicIsize,
    pub quit_requested: AtomicBool,
    pub hud_dirty: AtomicBool,
    pub overlay_dirty: AtomicBool,
    pub pending_settings: Mutex<Option<(Config, PathBuf)>>,
    /// Atomically synchronized monitor, active capture bounds, and display-change epoch.
    pub coord_ctx: Mutex<CoordContext>,
    /// Whether Skysurf's HUD/overlay is currently on screen.
    pub own_ui_visible: Arc<AtomicBool>,
    pub capture: CaptureWorker,
    uia: UiaWorker,
    user_override: AtomicBool,
    last_agent_pos: AtomicI64,
    /// Per-run cancellation flag checked during glides, drags, scrolls, typing, and shell calls.
    action_cancel: Mutex<Option<Arc<AtomicBool>>>,
    motion: tokio::sync::Mutex<()>,
}

impl Shared {
    pub fn emit(&self, ev: ShellEvent) {
        let _ = self.events.send(ev);
    }

    pub fn post(&self, msg: u32) {
        let h = self.ctrl_hwnd.load(Ordering::Acquire);
        if h != 0 {
            unsafe {
                let _ = PostMessageW(hwnd_from(h), msg, WPARAM(0), LPARAM(0));
            }
        }
    }

    pub fn notify_hud(&self) {
        if !self.hud_dirty.swap(true, Ordering::AcqRel) {
            self.post(shell::WM_APP_HUD);
        }
    }

    pub fn notify_overlay(&self) {
        if !self.overlay_dirty.swap(true, Ordering::AcqRel) {
            self.post(shell::WM_APP_OVERLAY);
        }
    }

    /// Atomically advances the display-change epoch and clears stale monitor/capture bounds
    /// under `coord_ctx`, serializing with `commit_capture_bounds_for_epoch`.
    pub fn invalidate_display_geometry(&self) {
        let mut ctx = self.coord_ctx.lock();
        self.capture.notify_display_change();
        ctx.display_epoch = self.capture.current_display_epoch();
        ctx.active_monitor = None;
        ctx.active_capture_bounds = None;
    }

    /// Monitor handle + full bounds for HUD/overlay placement (last committed, else active now).
    pub fn coord_monitor(&self) -> (isize, Rect) {
        if let Some(m) = self.coord_ctx.lock().active_monitor {
            return m;
        }
        let h = capture::active_monitor_handle();
        (h, capture::monitor_info(h).bounds)
    }

    /// Physical coordinate bounds for `0..1000` input mapping (active zoomed crop if set,
    /// otherwise the committed/live monitor bounds).
    pub fn coord_bounds(&self) -> Rect {
        let ctx = self.coord_ctx.lock();
        if let Some(b) = ctx.active_capture_bounds {
            return b;
        }
        if let Some((_, m)) = ctx.active_monitor {
            return m;
        }
        drop(ctx);
        let h = capture::active_monitor_handle();
        capture::monitor_info(h).bounds
    }

    fn mapper(&self) -> CoordMapper {
        CoordMapper::new(self.coord_bounds(), capture::virtual_desktop())
    }

    fn overlay_mapper(&self) -> CoordMapper {
        CoordMapper::new(self.coord_monitor().1, capture::virtual_desktop())
    }

    fn is_action_cancelled(&self) -> bool {
        self.action_cancel
            .lock()
            .as_ref()
            .is_some_and(|c| c.load(Ordering::Acquire))
    }

    fn current_cancel_flag(&self) -> Option<Arc<AtomicBool>> {
        self.action_cancel.lock().clone()
    }

    fn clipboard_owner_isize(&self) -> Result<isize> {
        let h = self.ctrl_hwnd.load(Ordering::Acquire);
        if h == 0 {
            bail!("Skysurf shell window is not running; cannot own clipboard");
        }
        Ok(h)
    }
}

/// Native Windows platform backend. Cheap to clone (shared `Arc`).
#[derive(Clone)]
pub struct WinPlatformBackend {
    shared: Arc<Shared>,
}

fn ease_in_out(t: f32) -> f32 {
    if t < 0.5 {
        4.0 * t * t * t
    } else {
        1.0 - (-2.0 * t + 2.0).powi(3) / 2.0
    }
}

impl WinPlatformBackend {
    pub fn new(config: Config) -> Result<(Self, UnboundedReceiver<ShellEvent>)> {
        unsafe {
            // Ignored when the manifest already set it (or on pre-1703 builds).
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }
        let (tx, rx) = mpsc::unbounded_channel();
        let hud = HudState {
            mode: config.general.mode,
            position: config.hud.bar_position,
            max_steps: config.general.max_steps,
            ..HudState::default()
        };
        let own_ui_visible = Arc::new(AtomicBool::new(false));
        let capture_worker = CaptureWorker::new(own_ui_visible.clone());
        let shared = Arc::new(Shared {
            config: RwLock::new(config),
            events: tx,
            hud: Mutex::new(hud),
            hud_max_revision: AtomicU64::new(0),
            overlay: Mutex::new(OverlayState::default()),
            ctrl_hwnd: AtomicIsize::new(0),
            quit_requested: AtomicBool::new(false),
            hud_dirty: AtomicBool::new(false),
            overlay_dirty: AtomicBool::new(false),
            pending_settings: Mutex::new(None),
            coord_ctx: Mutex::new(CoordContext {
                display_epoch: capture_worker.current_display_epoch(),
                active_monitor: None,
                active_capture_bounds: None,
                last_capture_epoch: 0,
            }),
            own_ui_visible,
            capture: capture_worker,
            uia: UiaWorker::new(),
            user_override: AtomicBool::new(false),
            last_agent_pos: AtomicI64::new(NO_POS),
            action_cancel: Mutex::new(None),
            motion: tokio::sync::Mutex::new(()),
        });
        Ok((Self { shared }, rx))
    }

    /// Runs the native UI (HUD, overlay, tray, hotkeys, settings) on the calling thread until
    /// `request_quit` is called. Call it from a dedicated thread (usually the main thread).
    pub fn run_shell_loop(&self) -> Result<()> {
        shell::run(self.shared.clone())
    }

    pub fn request_quit(&self) {
        self.shared.quit_requested.store(true, Ordering::Release);
        self.shared.post(shell::WM_APP_QUIT);
    }

    /// Applies a new config live (hotkeys re-registered, HUD position, Esc timing, ...).
    pub fn apply_config(&self, config: &Config) {
        *self.shared.config.write() = config.clone();
        {
            let mut hud = self.shared.hud.lock();
            hud.position = config.hud.bar_position;
        }
        self.shared.post(shell::WM_APP_CONFIG);
        self.shared.notify_hud();
    }

    /// Opens (or focuses) the native settings window on the UI thread.
    pub fn open_settings_dialog(&self, config: Config, config_path: PathBuf) {
        *self.shared.pending_settings.lock() = Some((config, config_path));
        self.shared.post(shell::WM_APP_SETTINGS);
    }

    /// Opens the Skysurf App Control Center URL in a clean standalone desktop app window.
    pub fn open_app_window(&self, url: &str) -> Result<()> {
        os_actions::open_app_window(url)
    }

    pub fn start_mic_capture(
        &self,
        sample_rate: u32,
        pcm_tx: mpsc::Sender<Vec<u8>>,
        level_tx: UnboundedSender<f32>,
    ) -> Result<MicCaptureGuard> {
        audio::start_capture(sample_rate, pcm_tx, level_tx)
    }

    pub fn set_startup_enabled(&self, enabled: bool) -> Result<()> {
        tray::set_startup_enabled(enabled)
    }

    pub fn is_startup_enabled(&self) -> bool {
        tray::is_startup_enabled()
    }

    // ---- motion helpers -------------------------------------------------------------------

    fn check_not_cancelled(&self) -> Result<()> {
        if self.shared.is_action_cancelled() {
            bail!("Action cancelled");
        }
        Ok(())
    }

    /// Checks whether the user physically moved the pointer away from `expected` past the
    /// configured override threshold.
    fn check_mouse_takeover(&self, expected: (i32, i32)) -> Result<()> {
        let (threshold, pause_on_override) = {
            let c = self.shared.config.read();
            (
                c.general.user_override_threshold_px.max(8),
                c.general.pause_on_user_mouse_override,
            )
        };
        if !pause_on_override {
            return Ok(());
        }
        let actual = input::cursor_pos();
        if (actual.0 - expected.0)
            .abs()
            .max((actual.1 - expected.1).abs())
            > threshold
        {
            self.shared.user_override.store(true, Ordering::Release);
            self.shared.last_agent_pos.store(NO_POS, Ordering::Release);
            bail!("User moved the mouse, pausing agent control");
        }
        Ok(())
    }

    /// Glides the agent cursor (and optionally the OS pointer) to normalized `(nx, ny)` in
    /// the current capture bounds. Returns the final physical target position `(px, py)`.
    /// Detects both cancellation and physical mouse takeover mid-motion.
    async fn glide(
        &self,
        nx: f32,
        ny: f32,
        move_os: bool,
        label: Option<&str>,
        duration_ms: u64,
    ) -> Result<(i32, i32)> {
        self.check_not_cancelled()?;
        let sh = &self.shared;
        let (threshold, pause_on_override, show_cursor) = {
            let c = sh.config.read();
            (
                c.general.user_override_threshold_px.max(8),
                c.general.pause_on_user_mouse_override,
                c.hud.show_agent_cursor,
            )
        };
        let mapper = sh.mapper();
        let ov_mapper = sh.overlay_mapper();
        let target = mapper.norm_to_physical(nx, ny);
        let (ov_tx, ov_ty) = ov_mapper.physical_to_norm(target.0, target.1);

        let start = if move_os {
            let now = input::cursor_pos();
            let last = sh.last_agent_pos.load(Ordering::Acquire);
            if pause_on_override && last != NO_POS {
                let (lx, ly) = unpack(last);
                if (now.0 - lx).abs().max((now.1 - ly).abs()) > threshold {
                    sh.user_override.store(true, Ordering::Release);
                    sh.last_agent_pos.store(NO_POS, Ordering::Release);
                    bail!("User moved the mouse, pausing agent control");
                }
            }
            now
        } else {
            let ov = sh.overlay.lock();
            if ov.cursor.visible {
                ov_mapper.norm_to_physical(ov.cursor.x, ov.cursor.y)
            } else {
                input::cursor_pos()
            }
        };

        {
            let mut ov = sh.overlay.lock();
            let (fx, fy) = if ov.cursor.visible {
                (ov.cursor.x, ov.cursor.y)
            } else {
                ov_mapper.physical_to_norm(start.0, start.1)
            };
            let c = &mut ov.cursor;
            c.visible = show_cursor;
            c.from_x = fx;
            c.from_y = fy;
            c.x = fx;
            c.y = fy;
            c.target_x = ov_tx;
            c.target_y = ov_ty;
            c.move_started_ms = now_epoch_ms();
            c.move_duration_ms = duration_ms;
            c.action_tag = label.map(str::to_string);
        }
        sh.notify_overlay();

        let steps = (duration_ms / 16).clamp(1, 120) as u32;
        let mut expected = start;
        for i in 1..=steps {
            tokio::time::sleep(Duration::from_millis(16)).await;
            self.check_not_cancelled()?;
            let t = ease_in_out(i as f32 / steps as f32);
            let px = start.0 + ((target.0 - start.0) as f32 * t).round() as i32;
            let py = start.1 + ((target.1 - start.1) as f32 * t).round() as i32;
            if move_os {
                self.check_mouse_takeover(expected)?;
                input::move_abs(&mapper, px, py)?;
                expected = (px, py);
                // Keep last_agent_pos current after every injected step so a mid-glide
                // cancellation never leaves a stale baseline for a replacement run.
                sh.last_agent_pos.store(pack(px, py), Ordering::Release);
            }
            let (cx, cy) = ov_mapper.physical_to_norm(px, py);
            let mut ov = sh.overlay.lock();
            ov.cursor.x = cx;
            ov.cursor.y = cy;
        }
        self.check_not_cancelled()?;
        if move_os {
            self.check_mouse_takeover(expected)?;
            input::move_abs(&mapper, target.0, target.1)?;
            sh.last_agent_pos
                .store(pack(target.0, target.1), Ordering::Release);
        }
        {
            let mut ov = sh.overlay.lock();
            ov.cursor.x = ov_tx;
            ov.cursor.y = ov_ty;
        }
        sh.notify_overlay();
        Ok(target)
    }

    fn glide_ms(&self) -> u64 {
        self.shared.config.read().hud.cursor_glide_ms.clamp(0, 2000)
    }

    fn push_ripple(&self, px: i32, py: i32, button: MouseButton, double_click: bool) {
        let (ox, oy) = self.shared.overlay_mapper().physical_to_norm(px, py);
        {
            let mut ov = self.shared.overlay.lock();
            ov.ripples.push(ClickRipple {
                x: ox,
                y: oy,
                button,
                double_click,
                created_at_ms: now_epoch_ms(),
                duration_ms: 520,
            });
            if ov.ripples.len() > 16 {
                ov.ripples.remove(0);
            }
        }
        self.shared.notify_overlay();
    }

    async fn type_short(&self, text: &str) -> Result<()> {
        let chars: Vec<char> = text.chars().collect();
        for chunk in chars.chunks(16) {
            self.check_not_cancelled()?;
            let inputs: Vec<_> = chunk.iter().flat_map(|&c| input::char_inputs(c)).collect();
            input::send_inputs(&inputs)?;
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        Ok(())
    }

    async fn type_via_clipboard(&self, text: &str) -> Result<()> {
        self.check_not_cancelled()?;
        let owner_raw = self.shared.clipboard_owner_isize()?;
        let saved = os_actions::get_clipboard().ok();
        let staged_seq = os_actions::set_clipboard_returning_seq(hwnd_from(owner_raw), text)?;
        tokio::time::sleep(Duration::from_millis(30)).await;
        // Verify our staged text is still the current clipboard entry before pasting so a
        // concurrent user copy during the wait is never accidentally pasted or overwritten.
        if os_actions::clipboard_sequence_number() != staged_seq {
            bail!("Clipboard changed before paste; aborted to avoid pasting different content");
        }
        let res = if self.shared.is_action_cancelled() {
            Err(anyhow!("Action cancelled"))
        } else {
            input::press_chord(&[input::VK_CONTROL, 0x56])
        };
        // Give the target time to read the clipboard before restoring it.
        tokio::time::sleep(Duration::from_millis(180)).await;
        if let Some(prev) = saved.filter(|s| !s.is_empty()) {
            // Restore previous clipboard ONLY if no other application/user modified it since staging.
            if let Err(e) = os_actions::restore_clipboard_if_seq_matches(
                hwnd_from(owner_raw),
                staged_seq,
                &prev,
            ) {
                tracing::debug!("failed to restore clipboard: {e}");
            }
        }
        res
    }
}

#[async_trait]
impl PlatformBackend for WinPlatformBackend {
    async fn capture_screen(
        &self,
        max_dim: u32,
        jpeg_quality: u8,
        region: Option<[f32; 4]>,
    ) -> Result<ScreenFrame> {
        let sh = &self.shared;
        let display_epoch = sh.coord_ctx.lock().display_epoch;
        let hmon = capture::active_monitor_handle();
        let bounds = capture::monitor_info(hmon).bounds;
        if sh.coord_ctx.lock().display_epoch != display_epoch {
            bail!("display layout changed while reading monitor bounds");
        }
        // Do NOT mutate active_monitor here: a cancelled run's recapture must not overwrite
        // the monitor used by a replacement run. The engine commits accepted capture bounds
        // via `commit_capture_bounds_for_epoch`.
        let frame = sh
            .capture
            .capture(CaptureParams {
                hmon,
                monitor_bounds: bounds,
                display_epoch,
                max_dim,
                jpeg_quality,
                region,
            })
            .await?;
        {
            let mut ctx = sh.coord_ctx.lock();
            if ctx.display_epoch != display_epoch {
                bail!("display layout changed while screenshot was in flight");
            }
            ctx.last_capture_epoch = display_epoch;
        }
        Ok(frame)
    }

    fn active_monitor(&self) -> MonitorInfo {
        capture::monitor_info(capture::active_monitor_handle())
    }

    fn active_window(&self) -> Option<WindowInfo> {
        os_actions::active_window()
    }

    fn list_windows(&self) -> Vec<WindowInfo> {
        os_actions::list_windows()
    }

    async fn capture_ui_elements(
        &self,
        capture_bounds: Rect,
        expected_hwnd: Option<u64>,
    ) -> Vec<UiElement> {
        self.shared.uia.capture(capture_bounds, expected_hwnd).await
    }

    fn cursor_position(&self) -> (i32, i32) {
        input::cursor_pos()
    }

    async fn move_mouse(
        &self,
        nx: f32,
        ny: f32,
        move_os_pointer: bool,
        label: Option<&str>,
    ) -> Result<()> {
        let _g = self.shared.motion.lock().await;
        self.glide(nx, ny, move_os_pointer, label, self.glide_ms())
            .await?;
        Ok(())
    }

    async fn click(
        &self,
        nx: f32,
        ny: f32,
        button: MouseButton,
        clicks: u8,
        label: Option<&str>,
    ) -> Result<()> {
        let _g = self.shared.motion.lock().await;
        let expected = self.glide(nx, ny, true, label, self.glide_ms()).await?;
        tokio::time::sleep(Duration::from_millis(25)).await;
        self.check_not_cancelled()?;
        self.check_mouse_takeover(expected)?;
        let clicks = clicks.clamp(1, 3);
        for i in 0..clicks {
            self.check_not_cancelled()?;
            self.check_mouse_takeover(expected)?;
            input::button(button, true)?;
            tokio::time::sleep(Duration::from_millis(12)).await;
            input::button(button, false)?;
            if i + 1 < clicks {
                tokio::time::sleep(Duration::from_millis(45)).await;
            }
        }
        self.push_ripple(expected.0, expected.1, button, clicks > 1);
        Ok(())
    }

    async fn drag(
        &self,
        from_x: f32,
        from_y: f32,
        to_x: f32,
        to_y: f32,
        label: Option<&str>,
    ) -> Result<()> {
        let _g = self.shared.motion.lock().await;
        let expected = self
            .glide(from_x, from_y, true, label, self.glide_ms())
            .await?;
        tokio::time::sleep(Duration::from_millis(40)).await;
        self.check_not_cancelled()?;
        self.check_mouse_takeover(expected)?;
        input::button(MouseButton::Left, true)?;
        tokio::time::sleep(Duration::from_millis(60)).await;

        let drag_res: Result<()> = async {
            self.check_not_cancelled()?;
            self.check_mouse_takeover(expected)?;
            let mapper = self.shared.mapper();
            let ov_mapper = self.shared.overlay_mapper();
            let p0 = mapper.norm_to_physical(from_x, from_y);
            let p1 = mapper.norm_to_physical(to_x, to_y);
            let (ox0, oy0) = ov_mapper.physical_to_norm(p0.0, p0.1);
            let (ox1, oy1) = ov_mapper.physical_to_norm(p1.0, p1.1);
            {
                let mut ov = self.shared.overlay.lock();
                ov.drag_trails.push(DragTrail {
                    from_x: ox0,
                    from_y: oy0,
                    to_x: ox1,
                    to_y: oy1,
                    created_at_ms: now_epoch_ms(),
                    duration_ms: 900,
                });
            }
            let end_pos = self.glide(to_x, to_y, true, label, 380).await?;
            tokio::time::sleep(Duration::from_millis(60)).await;
            self.check_not_cancelled()?;
            self.check_mouse_takeover(end_pos)?;
            Ok(())
        }
        .await;

        // Always release the mouse button, even on cancellation or takeover.
        let released = input::button(MouseButton::Left, false);
        drag_res?;
        released?;
        self.shared.notify_overlay();
        Ok(())
    }

    async fn type_text(&self, text: &str, submit: bool) -> Result<()> {
        self.check_not_cancelled()?;
        if text.chars().count() > 80 {
            self.type_via_clipboard(text).await?;
        } else {
            self.type_short(text).await?;
        }
        if submit {
            tokio::time::sleep(Duration::from_millis(40)).await;
            self.check_not_cancelled()?;
            input::key_tap(input::VK_RETURN)?;
        }
        Ok(())
    }

    async fn press_keys(&self, keys: &str) -> Result<()> {
        self.check_not_cancelled()?;
        let vks = input::parse_key_chord(keys)?;
        input::press_chord(&vks)
    }

    async fn scroll(
        &self,
        nx: Option<f32>,
        ny: Option<f32>,
        delta_y: i32,
        delta_x: i32,
    ) -> Result<()> {
        let _g = self.shared.motion.lock().await;
        self.check_not_cancelled()?;
        let expected = match (nx, ny) {
            (Some(x), Some(y)) => {
                self.glide(x, y, true, None, (self.glide_ms() / 2).max(60))
                    .await?
            }
            // Send wheel input directly at the current OS pointer without moving it,
            // recording its starting position so mid-scroll user movement still pauses.
            _ => input::cursor_pos(),
        };
        for (delta, horizontal) in [(delta_y, false), (delta_x, true)] {
            let notches = delta.clamp(-50, 50);
            for _ in 0..notches.unsigned_abs() {
                self.check_not_cancelled()?;
                self.check_mouse_takeover(expected)?;
                input::wheel(notches.signum() * input::WHEEL_DELTA, horizontal)?;
                tokio::time::sleep(Duration::from_millis(14)).await;
            }
        }
        Ok(())
    }

    async fn open_app(&self, name_or_path: &str, args: &[String]) -> Result<String> {
        let name = name_or_path.to_string();
        let args = args.to_vec();
        // Enforce the shell-disable policy on the RESOLVED launch target inside the worker.
        let deny_interpreters = !self.shared.config.read().safety.allow_shell_tool;
        tokio::task::spawn_blocking(move || {
            os_actions::open_app(&name, &args, deny_interpreters, None)
        })
        .await
        .map_err(|e| anyhow!("open_app task failed: {e}"))?
    }

    async fn resolve_app_targets(&self, name_or_path: &str) -> Vec<Option<String>> {
        let name = name_or_path.to_string();
        // A failed worker yields one unresolvable candidate (fail closed).
        tokio::task::spawn_blocking(move || os_actions::resolve_launch_targets(&name))
            .await
            .unwrap_or_else(|_| vec![None])
    }

    async fn open_app_reviewed(
        &self,
        name_or_path: &str,
        args: &[String],
        reviewed: &[Option<String>],
    ) -> Result<String> {
        let name = name_or_path.to_string();
        let args = args.to_vec();
        let reviewed = reviewed.to_vec();
        let deny_interpreters = !self.shared.config.read().safety.allow_shell_tool;
        tokio::task::spawn_blocking(move || {
            os_actions::open_app(&name, &args, deny_interpreters, Some(&reviewed))
        })
        .await
        .map_err(|e| anyhow!("open_app task failed: {e}"))?
    }

    async fn open_url(&self, url: &str) -> Result<()> {
        let url = url.to_string();
        tokio::task::spawn_blocking(move || os_actions::open_url(&url))
            .await
            .map_err(|e| anyhow!("open_url task failed: {e}"))?
    }

    async fn focus_window(&self, title_query: &str) -> Result<String> {
        let q = title_query.to_string();
        tokio::task::spawn_blocking(move || os_actions::focus_window(&q))
            .await
            .map_err(|e| anyhow!("focus_window task failed: {e}"))?
    }

    async fn media_control(&self, cmd: MediaCommand, repeat: u8) -> Result<()> {
        os_actions::media_control(cmd, repeat)
    }

    async fn window_control(&self, cmd: WindowCommand) -> Result<()> {
        tokio::task::spawn_blocking(move || os_actions::window_control(cmd))
            .await
            .map_err(|e| anyhow!("window_control task failed: {e}"))?
    }

    fn get_clipboard(&self) -> Result<String> {
        os_actions::get_clipboard()
    }

    fn set_clipboard(&self, text: &str) -> Result<()> {
        let owner = hwnd_from(self.shared.clipboard_owner_isize()?);
        os_actions::set_clipboard(owner, text)
    }

    async fn run_command(&self, command: &str, shell: &str) -> Result<CommandOutput> {
        if !self.shared.config.read().safety.allow_shell_tool {
            bail!("Shell commands are disabled (safety.allow_shell_tool = false)");
        }
        let cancel = self.shared.current_cancel_flag();
        os_actions::run_command(command, shell, cancel).await
    }

    fn update_hud(&self, state: HudState) {
        {
            let mut hud = self.shared.hud.lock();
            // Same rule as `MockPlatformBackend::update_hud`: versioned publishes older than the
            // highest accepted versioned revision are dropped; revision 0 is always accepted but
            // never lowers that high-water mark.
            if state.revision != 0 {
                let max_rev = self.shared.hud_max_revision.load(Ordering::Acquire);
                if state.revision < max_rev {
                    return;
                }
                self.shared
                    .hud_max_revision
                    .store(state.revision, Ordering::Release);
            }
            if !matches!(
                state.phase,
                HudPhase::Routing | HudPhase::Thinking | HudPhase::Acting | HudPhase::Confirming
            ) {
                // Task idle: forget the last agent pointer position so user mouse use between
                // tasks is never mistaken for an override.
                self.shared.last_agent_pos.store(NO_POS, Ordering::Release);
            }
            *hud = state;
        }
        self.shared.notify_hud();
    }

    fn add_annotation(&self, mut annotation: Annotation) {
        if annotation.created_at_ms == 0 {
            annotation.created_at_ms = now_epoch_ms();
        }
        // Transform annotation anchors, endpoints, and dimensions from the active capture grid
        // to the full-monitor overlay grid when a sub-rect capture grid is active (identity in
        // the full-monitor case).
        let cap_bounds = self.shared.coord_bounds();
        let mon_bounds = self.shared.coord_monitor().1;
        if cap_bounds != mon_bounds && mon_bounds.width > 0 && mon_bounds.height > 0 {
            let cap_mapper = self.shared.mapper();
            let ov_mapper = self.shared.overlay_mapper();
            let (px, py) = cap_mapper.norm_to_physical(annotation.x, annotation.y);
            let (ox, oy) = ov_mapper.physical_to_norm(px, py);
            annotation.x = ox;
            annotation.y = oy;
            if let (Some(tx), Some(ty)) = (annotation.to_x, annotation.to_y) {
                let (ptx, pty) = cap_mapper.norm_to_physical(tx, ty);
                let (otx, oty) = ov_mapper.physical_to_norm(ptx, pty);
                annotation.to_x = Some(otx);
                annotation.to_y = Some(oty);
            }
            let sx = cap_bounds.width as f32 / mon_bounds.width as f32;
            let sy = cap_bounds.height as f32 / mon_bounds.height as f32;
            annotation.width *= sx;
            annotation.height *= sy;
        }
        {
            let mut ov = self.shared.overlay.lock();
            ov.annotations.retain(|a| a.id != annotation.id);
            ov.annotations.push(annotation);
            if ov.annotations.len() > 24 {
                ov.annotations.remove(0);
            }
        }
        self.shared.notify_overlay();
    }

    fn clear_annotations(&self) {
        self.shared.overlay.lock().annotations.clear();
        self.shared.notify_overlay();
    }

    fn hide_agent_cursor(&self) {
        {
            let mut ov = self.shared.overlay.lock();
            ov.cursor.visible = false;
            ov.cursor.action_tag = None;
        }
        self.shared.notify_overlay();
    }

    fn overlay_snapshot(&self) -> OverlayState {
        self.shared.overlay.lock().clone()
    }

    fn take_user_mouse_override(&self) -> bool {
        self.shared.user_override.swap(false, Ordering::AcqRel)
    }

    fn set_action_cancel(&self, cancel: Option<Arc<AtomicBool>>) {
        // Reset agent pointer baseline whenever installing or clearing a run so a replacement
        // run never compares against a prior run's interrupted glide target.
        self.shared.last_agent_pos.store(NO_POS, Ordering::Release);
        *self.shared.action_cancel.lock() = cancel;
    }

    fn reset_coord_context(&self) {
        self.shared.last_agent_pos.store(NO_POS, Ordering::Release);
        let mut ctx = self.shared.coord_ctx.lock();
        ctx.active_monitor = None;
        ctx.active_capture_bounds = None;
    }

    fn commit_capture_bounds(&self, bounds: Rect) -> bool {
        let epoch = self.shared.coord_ctx.lock().last_capture_epoch;
        self.commit_capture_bounds_for_epoch(bounds, epoch)
    }

    fn commit_capture_bounds_for_epoch(&self, bounds: Rect, expected_epoch: u64) -> bool {
        let hmon = capture::monitor_handle_for_rect(bounds);
        let mon_bounds = capture::monitor_info(hmon).bounds;
        // Atomically verify the display epoch and publish both monitor and capture bounds
        // under `coord_ctx` so display-change invalidation cannot race with publication.
        let mut ctx = self.shared.coord_ctx.lock();
        if ctx.display_epoch != expected_epoch {
            return false;
        }
        ctx.active_monitor = Some((hmon, mon_bounds));
        ctx.active_capture_bounds = Some(bounds);
        true
    }
}
