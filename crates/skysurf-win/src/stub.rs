//! Headless non-Windows fallback supporting the common application interface of the native backend.
//! All platform calls are delegated to `skysurf_core::MockPlatformBackend`.
//! `mock()` and `emit_shell_event()` are headless-only test hooks.

use crate::events::{QuickSettingsPatch, ShellEvent};
use anyhow::{bail, Result};
use async_trait::async_trait;
use parking_lot::{Condvar, Mutex};
use skysurf_core::{
    Annotation, CommandOutput, Config, HudState, MediaCommand, MockPlatformBackend, MonitorInfo,
    MouseButton, OverlayState, PlatformBackend, Rect, ScreenFrame, UiElement, WindowCommand,
    WindowInfo,
};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};

/// Microphone guard placeholder (microphone capture is Windows-only).
#[derive(Debug)]
pub struct MicCaptureGuard {
    _private: (),
}

impl Drop for MicCaptureGuard {
    fn drop(&mut self) {}
}

struct StubInner {
    config: Mutex<Config>,
    events: UnboundedSender<ShellEvent>,
    quit: Mutex<bool>,
    quit_cv: Condvar,
    startup: AtomicBool,
}

/// Headless backend used on Linux/macOS for builds and tests.
#[derive(Clone)]
pub struct WinPlatformBackend {
    mock: MockPlatformBackend,
    inner: Arc<StubInner>,
}

impl WinPlatformBackend {
    pub fn new(config: Config) -> Result<(Self, UnboundedReceiver<ShellEvent>)> {
        let (tx, rx) = mpsc::unbounded_channel();
        let startup = config.general.start_on_login;
        Ok((
            Self {
                mock: MockPlatformBackend::new(),
                inner: Arc::new(StubInner {
                    config: Mutex::new(config),
                    events: tx,
                    quit: Mutex::new(false),
                    quit_cv: Condvar::new(),
                    startup: AtomicBool::new(startup),
                }),
            },
            rx,
        ))
    }

    /// Access to the underlying mock (call recording, canned frames) for tests.
    pub fn mock(&self) -> &MockPlatformBackend {
        &self.mock
    }

    /// Blocks until `request_quit` is called (there is no UI on this platform).
    pub fn run_shell_loop(&self) -> Result<()> {
        tracing::info!("skysurf-win: headless shell loop (non-Windows stub)");
        let mut quit = self.inner.quit.lock();
        while !*quit {
            self.inner.quit_cv.wait(&mut quit);
        }
        Ok(())
    }

    pub fn request_quit(&self) {
        *self.inner.quit.lock() = true;
        self.inner.quit_cv.notify_all();
    }

    pub fn apply_config(&self, config: &Config) {
        *self.inner.config.lock() = config.clone();
    }

    /// No native settings window here; emits a no-op settings patch so callers see a reply.
    pub fn open_settings_dialog(&self, config: Config, config_path: PathBuf) {
        tracing::info!(
            "settings dialog unavailable on this platform (config: {})",
            config_path.display()
        );
        let _ = self
            .inner
            .events
            .send(ShellEvent::QuickSettingsSubmitted(Box::new(
                QuickSettingsPatch {
                    base_active_llm_id: config.providers.active_llm_id,
                    base_active_decision_id: config.providers.active_decision_id,
                    ..QuickSettingsPatch::default()
                },
            )));
    }

    pub fn open_app_window(&self, _url: &str) -> Result<()> {
        bail!("opening the app window is only available on Windows")
    }

    pub fn start_mic_capture(
        &self,
        _sample_rate: u32,
        _pcm_tx: mpsc::Sender<Vec<u8>>,
        _level_tx: UnboundedSender<f32>,
    ) -> Result<MicCaptureGuard> {
        bail!("microphone capture is only available on Windows")
    }

    pub fn set_startup_enabled(&self, enabled: bool) -> Result<()> {
        self.inner.startup.store(enabled, Ordering::Relaxed);
        Ok(())
    }

    pub fn is_startup_enabled(&self) -> bool {
        self.inner.startup.load(Ordering::Relaxed)
    }

    /// Test hook: injects a shell event as if it came from the native UI.
    pub fn emit_shell_event(&self, event: ShellEvent) {
        let _ = self.inner.events.send(event);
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
        self.mock
            .capture_screen(max_dim, jpeg_quality, region)
            .await
    }
    fn active_monitor(&self) -> MonitorInfo {
        self.mock.active_monitor()
    }
    fn active_window(&self) -> Option<WindowInfo> {
        self.mock.active_window()
    }
    fn list_windows(&self) -> Vec<WindowInfo> {
        self.mock.list_windows()
    }
    async fn capture_ui_elements(
        &self,
        capture_bounds: Rect,
        expected_hwnd: Option<u64>,
    ) -> Vec<UiElement> {
        self.mock
            .capture_ui_elements(capture_bounds, expected_hwnd)
            .await
    }
    fn cursor_position(&self) -> (i32, i32) {
        self.mock.cursor_position()
    }
    async fn move_mouse(
        &self,
        nx: f32,
        ny: f32,
        move_os_pointer: bool,
        label: Option<&str>,
    ) -> Result<()> {
        self.mock.move_mouse(nx, ny, move_os_pointer, label).await
    }
    async fn click(
        &self,
        nx: f32,
        ny: f32,
        button: MouseButton,
        clicks: u8,
        label: Option<&str>,
    ) -> Result<()> {
        self.mock.click(nx, ny, button, clicks, label).await
    }
    async fn drag(
        &self,
        from_x: f32,
        from_y: f32,
        to_x: f32,
        to_y: f32,
        label: Option<&str>,
    ) -> Result<()> {
        self.mock.drag(from_x, from_y, to_x, to_y, label).await
    }
    async fn type_text(&self, text: &str, submit: bool) -> Result<()> {
        self.mock.type_text(text, submit).await
    }
    async fn press_keys(&self, keys: &str) -> Result<()> {
        crate::input::parse_key_chord(keys)?;
        self.mock.press_keys(keys).await
    }
    async fn scroll(
        &self,
        nx: Option<f32>,
        ny: Option<f32>,
        delta_y: i32,
        delta_x: i32,
    ) -> Result<()> {
        self.mock.scroll(nx, ny, delta_y, delta_x).await
    }
    async fn open_app(&self, name_or_path: &str, args: &[String]) -> Result<String> {
        self.mock.open_app(name_or_path, args).await
    }
    async fn open_url(&self, url: &str) -> Result<()> {
        self.mock.open_url(url).await
    }
    async fn focus_window(&self, title_query: &str) -> Result<String> {
        self.mock.focus_window(title_query).await
    }
    async fn media_control(&self, cmd: MediaCommand, repeat: u8) -> Result<()> {
        self.mock.media_control(cmd, repeat).await
    }
    async fn window_control(&self, cmd: WindowCommand) -> Result<()> {
        self.mock.window_control(cmd).await
    }
    fn get_clipboard(&self) -> Result<String> {
        self.mock.get_clipboard()
    }
    fn set_clipboard(&self, text: &str) -> Result<()> {
        self.mock.set_clipboard(text)
    }
    async fn run_command(&self, command: &str, shell: &str) -> Result<CommandOutput> {
        self.mock.run_command(command, shell).await
    }
    fn update_hud(&self, state: HudState) {
        self.mock.update_hud(state)
    }
    fn add_annotation(&self, annotation: Annotation) {
        self.mock.add_annotation(annotation)
    }
    fn clear_annotations(&self) {
        self.mock.clear_annotations()
    }
    fn hide_agent_cursor(&self) {
        self.mock.hide_agent_cursor()
    }
    fn overlay_snapshot(&self) -> OverlayState {
        self.mock.overlay_snapshot()
    }
    fn take_user_mouse_override(&self) -> bool {
        self.mock.take_user_mouse_override()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stub_backend_round_trips() {
        let (backend, mut rx) = WinPlatformBackend::new(Config::default()).unwrap();
        backend
            .click(500.0, 500.0, MouseButton::Left, 1, Some("OK"))
            .await
            .unwrap();
        assert!(backend.overlay_snapshot().cursor.visible);
        assert!(backend.press_keys("ctrl+bogus").await.is_err());
        backend.set_startup_enabled(true).unwrap();
        assert!(backend.is_startup_enabled());
        backend.open_settings_dialog(Config::default(), PathBuf::from("x.toml"));
        assert!(matches!(
            rx.recv().await,
            Some(ShellEvent::QuickSettingsSubmitted(_))
        ));

        let b2 = backend.clone();
        let t = std::thread::spawn(move || b2.run_shell_loop());
        backend.request_quit();
        t.join().unwrap().unwrap();
    }
}
