use crate::actions::{Annotation, MediaCommand, MouseButton, WindowCommand};
use crate::hud::{HudState, OverlayState};
use crate::types::{MonitorInfo, Rect, ScreenFrame, UiElement, WindowInfo};
use anyhow::Result;
use async_trait::async_trait;
use parking_lot::Mutex;
use std::sync::Arc;

/// Output from executing a local shell command.
#[derive(Debug, Clone)]
pub struct CommandOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Platform abstraction decoupling Skysurf's AI & agent engine from Windows Win32/DXGI/UIA APIs.
/// Implemented by `skysurf-win` on Windows and by `MockPlatformBackend` for headless Linux tests.
#[async_trait]
pub trait PlatformBackend: Send + Sync {
    /// Captures the active monitor (or an optional normalized region `[x, y, w, h]` in 0..1000).
    async fn capture_screen(
        &self,
        max_dim: u32,
        jpeg_quality: u8,
        region: Option<[f32; 4]>,
    ) -> Result<ScreenFrame>;

    /// Returns information about the primary/active monitor.
    fn active_monitor(&self) -> MonitorInfo;

    /// Returns metadata for the current foreground window.
    fn active_window(&self) -> Option<WindowInfo>;

    /// Enumerates visible top-level windows.
    fn list_windows(&self) -> Vec<WindowInfo>;

    /// Extracts interactive UI Automation elements from the foreground window.
    async fn capture_ui_elements(&self, capture_bounds: Rect) -> Vec<UiElement>;

    /// Current physical cursor position `(x, y)`.
    fn cursor_position(&self) -> (i32, i32);

    /// Smoothly moves cursor (driving both the visual overlay and OS pointer when `move_os_pointer` is true).
    async fn move_mouse(
        &self,
        nx: f32,
        ny: f32,
        move_os_pointer: bool,
        label: Option<&str>,
    ) -> Result<()>;

    /// Performs a mouse click at normalized coordinates `(nx, ny)`.
    async fn click(
        &self,
        nx: f32,
        ny: f32,
        button: MouseButton,
        clicks: u8,
        label: Option<&str>,
    ) -> Result<()>;

    /// Smoothly drags from `(from_x, from_y)` to `(to_x, to_y)` in normalized 0..1000 space.
    async fn drag(
        &self,
        from_x: f32,
        from_y: f32,
        to_x: f32,
        to_y: f32,
        label: Option<&str>,
    ) -> Result<()>;

    /// Types Unicode text at the current input focus.
    async fn type_text(&self, text: &str, submit: bool) -> Result<()>;

    /// Sends a keyboard chord (e.g. `"ctrl+c"`, `"alt+tab"`, `"enter"`).
    async fn press_keys(&self, keys: &str) -> Result<()>;

    /// Scrolls the mouse wheel at normalized coordinates `(nx, ny)`.
    async fn scroll(&self, nx: f32, ny: f32, delta_y: i32, delta_x: i32) -> Result<()>;

    /// Launches a Windows app or executable by friendly name or path.
    async fn open_app(&self, name_or_path: &str, args: &[String]) -> Result<String>;

    /// Opens a URL in the system default browser.
    async fn open_url(&self, url: &str) -> Result<()>;

    /// Focuses the first visible window whose title or process matches `title_query`.
    async fn focus_window(&self, title_query: &str) -> Result<String>;

    /// Executes immediate media/volume hardware key actions.
    async fn media_control(&self, cmd: MediaCommand, repeat: u8) -> Result<()>;

    /// Executes immediate window management commands.
    async fn window_control(&self, cmd: WindowCommand) -> Result<()>;

    /// Reads plain text from the system clipboard.
    fn get_clipboard(&self) -> Result<String>;

    /// Writes plain text to the system clipboard.
    fn set_clipboard(&self, text: &str) -> Result<()>;

    /// Runs a PowerShell or CMD command with a bounded timeout.
    async fn run_command(&self, command: &str, shell: &str) -> Result<CommandOutput>;

    /// Pushes updated HUD pill state to the native layered overlay window.
    fn update_hud(&self, state: HudState);

    /// Pushes an on-screen annotation to the transparent full-screen overlay.
    fn add_annotation(&self, annotation: Annotation);

    /// Clears all active on-screen annotations.
    fn clear_annotations(&self);

    /// Hides the animated visual agent cursor.
    fn hide_agent_cursor(&self);

    /// Reads the latest overlay state snapshot (useful for testing & sync).
    fn overlay_snapshot(&self) -> OverlayState;

    /// Returns true if the user physically moved the mouse unexpectedly since the last agent motion.
    fn take_user_mouse_override(&self) -> bool {
        false
    }
}

/// Recorded mock invocation for deterministic integration tests.
#[derive(Debug, Clone, PartialEq)]
pub struct RecordedCall {
    pub kind: String,
    pub detail: String,
}

/// Fully functional in-memory mock backend for automated Linux & CI tests.
#[derive(Clone, Default)]
pub struct MockPlatformBackend {
    pub calls: Arc<Mutex<Vec<RecordedCall>>>,
    pub hud_history: Arc<Mutex<Vec<HudState>>>,
    pub overlay: Arc<Mutex<OverlayState>>,
    pub clipboard: Arc<Mutex<String>>,
    pub mock_windows: Arc<Mutex<Vec<WindowInfo>>>,
    pub mock_ui_elements: Arc<Mutex<Vec<UiElement>>>,
    pub mock_frame: Arc<Mutex<Option<ScreenFrame>>>,
    pub trigger_user_override: Arc<Mutex<bool>>,
}

impl MockPlatformBackend {
    pub fn new() -> Self {
        let backend = Self::default();
        backend.mock_windows.lock().push(WindowInfo {
            hwnd: 1001,
            title: "Settings".to_string(),
            process_name: "SystemSettings.exe".to_string(),
            bounds: Rect::new(0, 0, 1920, 1080),
            is_foreground: true,
            is_minimized: false,
        });
        backend
    }

    fn record(&self, kind: &str, detail: impl Into<String>) {
        self.calls.lock().push(RecordedCall {
            kind: kind.to_string(),
            detail: detail.into(),
        });
    }
}

#[async_trait]
impl PlatformBackend for MockPlatformBackend {
    async fn capture_screen(
        &self,
        _max_dim: u32,
        _jpeg_quality: u8,
        region: Option<[f32; 4]>,
    ) -> Result<ScreenFrame> {
        self.record("capture_screen", format!("{region:?}"));
        if let Some(frame) = self.mock_frame.lock().clone() {
            return Ok(frame);
        }
        // Minimal valid 1x1 JPEG header placeholder for mock runs
        Ok(ScreenFrame {
            jpeg_bytes: vec![0xFF, 0xD8, 0xFF, 0xD9],
            image_width: 1280,
            image_height: 720,
            capture_bounds: Rect::new(0, 0, 1920, 1080),
            virtual_desktop: Rect::new(0, 0, 1920, 1080),
            luma_signature: vec![64u8; crate::frame_diff::SIGNATURE_LEN],
            capture_ms: 4,
        })
    }

    fn active_monitor(&self) -> MonitorInfo {
        MonitorInfo::default()
    }

    fn active_window(&self) -> Option<WindowInfo> {
        self.mock_windows
            .lock()
            .iter()
            .find(|w| w.is_foreground)
            .cloned()
    }

    fn list_windows(&self) -> Vec<WindowInfo> {
        self.mock_windows.lock().clone()
    }

    async fn capture_ui_elements(&self, _capture_bounds: Rect) -> Vec<UiElement> {
        self.mock_ui_elements.lock().clone()
    }

    fn cursor_position(&self) -> (i32, i32) {
        (960, 540)
    }

    async fn move_mouse(
        &self,
        nx: f32,
        ny: f32,
        move_os_pointer: bool,
        label: Option<&str>,
    ) -> Result<()> {
        self.record(
            "move_mouse",
            format!("{nx:.1},{ny:.1} os={move_os_pointer} label={label:?}"),
        );
        let mut ov = self.overlay.lock();
        ov.cursor.visible = true;
        ov.cursor.x = nx;
        ov.cursor.y = ny;
        ov.cursor.action_tag = label.map(ToString::to_string);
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
        self.record(
            "click",
            format!("{nx:.1},{ny:.1} {button:?} x{clicks} label={label:?}"),
        );
        let mut ov = self.overlay.lock();
        ov.cursor.visible = true;
        ov.cursor.x = nx;
        ov.cursor.y = ny;
        ov.cursor.action_tag = label.map(ToString::to_string);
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
        self.record(
            "drag",
            format!("{from_x:.1},{from_y:.1}->{to_x:.1},{to_y:.1} label={label:?}"),
        );
        Ok(())
    }

    async fn type_text(&self, text: &str, submit: bool) -> Result<()> {
        self.record("type_text", format!("{text} submit={submit}"));
        Ok(())
    }

    async fn press_keys(&self, keys: &str) -> Result<()> {
        self.record("press_keys", keys.to_string());
        Ok(())
    }

    async fn scroll(&self, nx: f32, ny: f32, delta_y: i32, delta_x: i32) -> Result<()> {
        self.record(
            "scroll",
            format!("{nx:.1},{ny:.1} dy={delta_y} dx={delta_x}"),
        );
        Ok(())
    }

    async fn open_app(&self, name_or_path: &str, args: &[String]) -> Result<String> {
        self.record("open_app", format!("{name_or_path} {args:?}"));
        Ok(format!("Launched {name_or_path}"))
    }

    async fn open_url(&self, url: &str) -> Result<()> {
        self.record("open_url", url.to_string());
        Ok(())
    }

    async fn focus_window(&self, title_query: &str) -> Result<String> {
        self.record("focus_window", title_query.to_string());
        Ok(format!("Focused {title_query}"))
    }

    async fn media_control(&self, cmd: MediaCommand, repeat: u8) -> Result<()> {
        self.record("media_control", format!("{cmd:?} x{repeat}"));
        Ok(())
    }

    async fn window_control(&self, cmd: WindowCommand) -> Result<()> {
        self.record("window_control", format!("{cmd:?}"));
        Ok(())
    }

    fn get_clipboard(&self) -> Result<String> {
        Ok(self.clipboard.lock().clone())
    }

    fn set_clipboard(&self, text: &str) -> Result<()> {
        *self.clipboard.lock() = text.to_string();
        self.record("set_clipboard", text.to_string());
        Ok(())
    }

    async fn run_command(&self, command: &str, shell: &str) -> Result<CommandOutput> {
        self.record("run_command", format!("{shell}: {command}"));
        Ok(CommandOutput {
            exit_code: 0,
            stdout: "mock ok".to_string(),
            stderr: String::new(),
        })
    }

    fn update_hud(&self, state: HudState) {
        self.hud_history.lock().push(state);
    }

    fn add_annotation(&self, annotation: Annotation) {
        self.record(
            "annotate",
            format!("{:?} {:?}", annotation.kind, annotation.label),
        );
        self.overlay.lock().annotations.push(annotation);
    }

    fn clear_annotations(&self) {
        self.record("clear_annotations", "");
        self.overlay.lock().annotations.clear();
    }

    fn hide_agent_cursor(&self) {
        self.overlay.lock().cursor.visible = false;
    }

    fn overlay_snapshot(&self) -> OverlayState {
        self.overlay.lock().clone()
    }

    fn take_user_mouse_override(&self) -> bool {
        let mut flag = self.trigger_user_override.lock();
        let val = *flag;
        *flag = false;
        val
    }
}
