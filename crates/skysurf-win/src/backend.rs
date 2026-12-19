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
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicIsize, Ordering};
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

/// State shared between async callers (agent) and the UI/shell thread.
pub(crate) struct Shared {
    pub config: RwLock<Config>,
    pub events: UnboundedSender<ShellEvent>,
    pub hud: Mutex<HudState>,
    pub overlay: Mutex<OverlayState>,
    /// Control window of the running shell loop (0 when not running).
    pub ctrl_hwnd: AtomicIsize,
    pub quit_requested: AtomicBool,
    pub hud_dirty: AtomicBool,
    pub overlay_dirty: AtomicBool,
    pub pending_settings: Mutex<Option<(Config, PathBuf)>>,
    /// Monitor (`HMONITOR`, bounds) that normalized coordinates refer to (last capture).
    pub active_monitor: Mutex<Option<(isize, Rect)>>,
    /// Whether Skysurf's HUD/overlay is currently on screen.
    pub own_ui_visible: AtomicBool,
    pub capture: CaptureWorker,
    uia: UiaWorker,
    user_override: AtomicBool,
    last_agent_pos: AtomicI64,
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

    /// Monitor handle + bounds for normalized coordinates (last captured, else active now).
    pub fn coord_monitor(&self) -> (isize, Rect) {
        if let Some(m) = *self.active_monitor.lock() {
            return m;
        }
        let h = capture::active_monitor_handle();
        (h, capture::monitor_info(h).bounds)
    }

    fn mapper(&self) -> CoordMapper {
        CoordMapper::new(self.coord_monitor().1, capture::virtual_desktop())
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
        let shared = Arc::new(Shared {
            config: RwLock::new(config),
            events: tx,
            hud: Mutex::new(hud),
            overlay: Mutex::new(OverlayState::default()),
            ctrl_hwnd: AtomicIsize::new(0),
            quit_requested: AtomicBool::new(false),
            hud_dirty: AtomicBool::new(false),
            overlay_dirty: AtomicBool::new(false),
            pending_settings: Mutex::new(None),
            active_monitor: Mutex::new(None),
            own_ui_visible: AtomicBool::new(false),
            capture: CaptureWorker::new(),
            uia: UiaWorker::new(),
            user_override: AtomicBool::new(false),
            last_agent_pos: AtomicI64::new(NO_POS),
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

    /// Glides the agent cursor (and optionally the OS pointer) to normalized `(nx, ny)`.
    /// Detects the user grabbing the mouse mid-motion and aborts with `user_override` set.
    async fn glide(
        &self,
        nx: f32,
        ny: f32,
        move_os: bool,
        label: Option<&str>,
        duration_ms: u64,
    ) -> Result<()> {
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
        let target = mapper.norm_to_physical(nx, ny);

        let start = if move_os {
            let now = input::cursor_pos();
            let last = sh.last_agent_pos.load(Ordering::Acquire);
            if move_os && pause_on_override && last != NO_POS {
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
                mapper.norm_to_physical(ov.cursor.x, ov.cursor.y)
            } else {
                input::cursor_pos()
            }
        };

        {
            let mut ov = sh.overlay.lock();
            let (fx, fy) = if ov.cursor.visible {
                (ov.cursor.x, ov.cursor.y)
            } else {
                mapper.physical_to_norm(start.0, start.1)
            };
            let c = &mut ov.cursor;
            c.visible = show_cursor;
            c.from_x = fx;
            c.from_y = fy;
            c.x = fx;
            c.y = fy;
            c.target_x = nx;
            c.target_y = ny;
            c.move_started_ms = now_epoch_ms();
            c.move_duration_ms = duration_ms;
            c.action_tag = label.map(str::to_string);
        }
        sh.notify_overlay();

        let steps = (duration_ms / 16).clamp(1, 120) as u32;
        let mut expected = start;
        for i in 1..=steps {
            tokio::time::sleep(Duration::from_millis(16)).await;
            let t = ease_in_out(i as f32 / steps as f32);
            let px = start.0 + ((target.0 - start.0) as f32 * t).round() as i32;
            let py = start.1 + ((target.1 - start.1) as f32 * t).round() as i32;
            if move_os {
                let actual = input::cursor_pos();
                if pause_on_override
                    && (actual.0 - expected.0)
                        .abs()
                        .max((actual.1 - expected.1).abs())
                        > threshold
                {
                    sh.user_override.store(true, Ordering::Release);
                    sh.last_agent_pos.store(NO_POS, Ordering::Release);
                    bail!("User moved the mouse, pausing agent control");
                }
                input::move_abs(&mapper, px, py)?;
                expected = (px, py);
            }
            let (cx, cy) = mapper.physical_to_norm(px, py);
            let mut ov = sh.overlay.lock();
            ov.cursor.x = cx;
            ov.cursor.y = cy;
        }
        if move_os {
            input::move_abs(&mapper, target.0, target.1)?;
            sh.last_agent_pos
                .store(pack(target.0, target.1), Ordering::Release);
        }
        {
            let mut ov = sh.overlay.lock();
            ov.cursor.x = nx;
            ov.cursor.y = ny;
        }
        sh.notify_overlay();
        Ok(())
    }

    fn glide_ms(&self) -> u64 {
        self.shared.config.read().hud.cursor_glide_ms.clamp(0, 2000)
    }

    fn push_ripple(&self, nx: f32, ny: f32, button: MouseButton, double_click: bool) {
        {
            let mut ov = self.shared.overlay.lock();
            ov.ripples.push(ClickRipple {
                x: nx,
                y: ny,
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
            let inputs: Vec<_> = chunk.iter().flat_map(|&c| input::char_inputs(c)).collect();
            input::send_inputs(&inputs)?;
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        Ok(())
    }

    async fn type_via_clipboard(&self, text: &str) -> Result<()> {
        let saved = os_actions::get_clipboard().ok();
        os_actions::set_clipboard(text)?;
        tokio::time::sleep(Duration::from_millis(30)).await;
        let res = input::press_chord(&[input::VK_CONTROL, 0x56]);
        // Give the target time to read the clipboard before restoring it.
        tokio::time::sleep(Duration::from_millis(180)).await;
        if let Some(prev) = saved.filter(|s| !s.is_empty()) {
            if let Err(e) = os_actions::set_clipboard(&prev) {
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
        let hmon = capture::active_monitor_handle();
        let bounds = capture::monitor_info(hmon).bounds;
        *sh.active_monitor.lock() = Some((hmon, bounds));
        let force_gdi = !sh.capture.own_ui_excluded() && sh.own_ui_visible.load(Ordering::Acquire);
        sh.capture
            .capture(CaptureParams {
                hmon,
                monitor_bounds: bounds,
                max_dim,
                jpeg_quality,
                region,
                force_gdi,
            })
            .await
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

    async fn capture_ui_elements(&self, capture_bounds: Rect) -> Vec<UiElement> {
        self.shared.uia.capture(capture_bounds).await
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
            .await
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
        self.glide(nx, ny, true, label, self.glide_ms()).await?;
        tokio::time::sleep(Duration::from_millis(25)).await;
        let clicks = clicks.clamp(1, 3);
        for i in 0..clicks {
            input::button(button, true)?;
            tokio::time::sleep(Duration::from_millis(12)).await;
            input::button(button, false)?;
            if i + 1 < clicks {
                tokio::time::sleep(Duration::from_millis(45)).await;
            }
        }
        self.push_ripple(nx, ny, button, clicks > 1);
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
        self.glide(from_x, from_y, true, label, self.glide_ms())
            .await?;
        tokio::time::sleep(Duration::from_millis(40)).await;
        input::button(MouseButton::Left, true)?;
        tokio::time::sleep(Duration::from_millis(60)).await;
        {
            let mut ov = self.shared.overlay.lock();
            ov.drag_trails.push(DragTrail {
                from_x,
                from_y,
                to_x,
                to_y,
                created_at_ms: now_epoch_ms(),
                duration_ms: 900,
            });
        }
        let moved = self.glide(to_x, to_y, true, label, 380).await;
        tokio::time::sleep(Duration::from_millis(60)).await;
        // Always release the button, even if the user interrupted the motion.
        let released = input::button(MouseButton::Left, false);
        moved?;
        released?;
        self.shared.notify_overlay();
        Ok(())
    }

    async fn type_text(&self, text: &str, submit: bool) -> Result<()> {
        if text.chars().count() > 80 {
            self.type_via_clipboard(text).await?;
        } else {
            self.type_short(text).await?;
        }
        if submit {
            tokio::time::sleep(Duration::from_millis(40)).await;
            input::key_tap(input::VK_RETURN)?;
        }
        Ok(())
    }

    async fn press_keys(&self, keys: &str) -> Result<()> {
        let vks = input::parse_key_chord(keys)?;
        input::press_chord(&vks)
    }

    async fn scroll(&self, nx: f32, ny: f32, delta_y: i32, delta_x: i32) -> Result<()> {
        let _g = self.shared.motion.lock().await;
        self.glide(nx, ny, true, None, (self.glide_ms() / 2).max(60))
            .await?;
        for (delta, horizontal) in [(delta_y, false), (delta_x, true)] {
            let notches = delta.clamp(-50, 50);
            for _ in 0..notches.unsigned_abs() {
                input::wheel(notches.signum() * input::WHEEL_DELTA, horizontal)?;
                tokio::time::sleep(Duration::from_millis(14)).await;
            }
        }
        Ok(())
    }

    async fn open_app(&self, name_or_path: &str, args: &[String]) -> Result<String> {
        let name = name_or_path.to_string();
        let args = args.to_vec();
        tokio::task::spawn_blocking(move || os_actions::open_app(&name, &args))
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
        os_actions::set_clipboard(text)
    }

    async fn run_command(&self, command: &str, shell: &str) -> Result<CommandOutput> {
        if !self.shared.config.read().safety.allow_shell_tool {
            bail!("Shell commands are disabled (safety.allow_shell_tool = false)");
        }
        os_actions::run_command(command, shell).await
    }

    fn update_hud(&self, state: HudState) {
        if !matches!(
            state.phase,
            HudPhase::Routing | HudPhase::Thinking | HudPhase::Acting | HudPhase::Confirming
        ) {
            // Task idle: forget the last agent pointer position so user mouse use between
            // tasks is never mistaken for an override.
            self.shared.last_agent_pos.store(NO_POS, Ordering::Release);
        }
        *self.shared.hud.lock() = state;
        self.shared.notify_hud();
    }

    fn add_annotation(&self, mut annotation: Annotation) {
        if annotation.created_at_ms == 0 {
            annotation.created_at_ms = now_epoch_ms();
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
}
