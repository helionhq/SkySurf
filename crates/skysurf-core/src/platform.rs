use crate::actions::{Annotation, MediaCommand, MouseButton, WindowCommand};
use crate::hud::{HudState, OverlayState};
use crate::types::{MonitorInfo, Rect, ScreenFrame, UiElement, WindowInfo};
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use parking_lot::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

/// Standard valid 1x1 gray JFIF JPEG fixture used by `MockPlatformBackend`.
const MOCK_VALID_1X1_JPEG: &[u8] = &[
    0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46, 0x49, 0x46, 0x00, 0x01, 0x01, 0x01, 0x00, 0x48,
    0x00, 0x48, 0x00, 0x00, 0xFF, 0xDB, 0x00, 0x43, 0x00, 0x08, 0x06, 0x06, 0x07, 0x06, 0x05, 0x08,
    0x07, 0x07, 0x07, 0x09, 0x09, 0x08, 0x0A, 0x0C, 0x14, 0x0D, 0x0C, 0x0B, 0x0B, 0x0C, 0x19, 0x12,
    0x13, 0x0F, 0x14, 0x1D, 0x1A, 0x1F, 0x1E, 0x1D, 0x1A, 0x1C, 0x1C, 0x20, 0x24, 0x2E, 0x27, 0x20,
    0x22, 0x2C, 0x23, 0x1C, 0x1C, 0x28, 0x37, 0x29, 0x2C, 0x30, 0x31, 0x34, 0x34, 0x34, 0x1F, 0x27,
    0x39, 0x3D, 0x38, 0x32, 0x3C, 0x2E, 0x33, 0x34, 0x32, 0xFF, 0xC0, 0x00, 0x0B, 0x08, 0x00, 0x01,
    0x00, 0x01, 0x01, 0x01, 0x11, 0x00, 0xFF, 0xC4, 0x00, 0x14, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x08, 0xFF, 0xC4, 0x00, 0x14,
    0x10, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0xFF, 0xDA, 0x00, 0x08, 0x01, 0x01, 0x00, 0x00, 0x3F, 0x00, 0x7F, 0x00, 0xFF, 0xD9,
];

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
    /// When `expected_hwnd` is provided, rejects or skips the walk if the foreground window changed.
    async fn capture_ui_elements(
        &self,
        capture_bounds: Rect,
        expected_hwnd: Option<u64>,
    ) -> Vec<UiElement>;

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

    /// Scrolls the mouse wheel at optional normalized coordinates `(nx, ny)`.
    /// When `nx` or `ny` is `None`, sends wheel input at the current OS pointer without moving it.
    async fn scroll(
        &self,
        nx: Option<f32>,
        ny: Option<f32>,
        delta_y: i32,
        delta_x: i32,
    ) -> Result<()>;

    /// Launches a Windows app or executable by friendly name or path.
    async fn open_app(&self, name_or_path: &str, args: &[String]) -> Result<String>;

    /// Resolves, IN LAUNCH ORDER, every candidate that `open_app(name_or_path, ..)` may attempt
    /// (for example the executable behind a Start-menu shortcut or friendly alias), without
    /// launching anything, so shell/confirmation policy can be applied to what would actually run.
    /// Each entry is `Some(target)` or `None` when that candidate's target cannot be determined.
    /// The default treats the requested name as the only candidate (no platform-side resolution).
    async fn resolve_app_targets(&self, name_or_path: &str) -> Vec<Option<String>> {
        vec![Some(name_or_path.trim().to_string())]
    }

    /// Launches like [`Self::open_app`], but ONLY if the platform's current candidate list still
    /// equals `reviewed` (the list [`Self::resolve_app_targets`] returned when safety policy was
    /// applied). If a candidate's target changed in between, the launch is refused so the caller
    /// can re-authorize. The default has no platform-side resolution and simply launches.
    async fn open_app_reviewed(
        &self,
        name_or_path: &str,
        args: &[String],
        reviewed: &[Option<String>],
    ) -> Result<String> {
        let _ = reviewed;
        self.open_app(name_or_path, args).await
    }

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

    /// Associates a per-run cancellation flag with the backend so in-flight mouse glides,
    /// drags, scrolls, typing, and shell commands abort immediately on Stop.
    fn set_action_cancel(&self, _cancel: Option<Arc<AtomicBool>>) {}

    /// Clears any cached coordinate monitor / crop rectangle at the start of a new command so
    /// fast commands target the current foreground monitor instead of a stale prior capture.
    fn reset_coord_context(&self) {}

    /// Updates the active coordinate bounds to the monitor/crop accepted by the current run.
    /// Returns `true` if accepted, or `false` if rejected because the display layout changed
    /// since the frame was captured.
    fn commit_capture_bounds(&self, _bounds: Rect) -> bool {
        true
    }

    /// Updates the active coordinate bounds while atomically verifying that `expected_epoch`
    /// still matches the current display-layout epoch.
    fn commit_capture_bounds_for_epoch(&self, bounds: Rect, _expected_epoch: u64) -> bool {
        self.commit_capture_bounds(bounds)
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
    /// Highest non-zero `HudState::revision` accepted by `update_hud` (see its rule).
    pub hud_max_revision: Arc<Mutex<u64>>,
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
        // Decodable 1x1 JPEG fixture with truthful dimensions
        Ok(ScreenFrame {
            jpeg_bytes: MOCK_VALID_1X1_JPEG.to_vec(),
            image_width: 1,
            image_height: 1,
            capture_bounds: Rect::new(0, 0, 1920, 1080),
            monitor_bounds: Rect::new(0, 0, 1920, 1080),
            display_epoch: 0,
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

    async fn capture_ui_elements(
        &self,
        _capture_bounds: Rect,
        expected_hwnd: Option<u64>,
    ) -> Vec<UiElement> {
        if let Some(expected) = expected_hwnd {
            if let Some(fg) = self.active_window() {
                if fg.hwnd != expected {
                    return Vec::new();
                }
            }
        }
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

    async fn scroll(
        &self,
        nx: Option<f32>,
        ny: Option<f32>,
        delta_y: i32,
        delta_x: i32,
    ) -> Result<()> {
        let pos = match (nx, ny) {
            (Some(x), Some(y)) => format!("{x:.1},{y:.1}"),
            _ => "cursor".to_string(),
        };
        self.record("scroll", format!("{pos} dy={delta_y} dx={delta_x}"));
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
        let q = title_query.to_ascii_lowercase();
        let mut wins = self.mock_windows.lock();
        let matched_idx = wins.iter().position(|w| {
            w.title.to_ascii_lowercase().contains(&q)
                || w.process_name.to_ascii_lowercase().contains(&q)
        });
        let Some(idx) = matched_idx else {
            return Err(anyhow!("No visible window matching \"{title_query}\""));
        };
        let title = wins[idx].title.clone();
        for (i, w) in wins.iter_mut().enumerate() {
            w.is_foreground = i == idx;
            if i == idx {
                w.is_minimized = false;
            }
        }
        Ok(format!("Focused {title}"))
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
        let mut hist = self.hud_history.lock();
        // Versioned publishes older than the highest accepted versioned revision are dropped;
        // revision 0 (unversioned) is always accepted but never resets that high-water mark.
        // The native Windows backend applies the identical rule.
        if state.revision != 0 {
            let mut max_rev = self.hud_max_revision.lock();
            if state.revision < *max_rev {
                return;
            }
            *max_rev = state.revision;
        }
        hist.push(state);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unversioned_hud_publish_does_not_reset_stale_revision_check() {
        let mock = MockPlatformBackend::new();
        let at = |revision: u64| HudState {
            revision,
            ..HudState::default()
        };
        mock.update_hud(at(5));
        mock.update_hud(at(0));
        mock.update_hud(at(3)); // stale versioned publish: must be dropped
        mock.update_hud(at(6));
        let revs: Vec<u64> = mock.hud_history.lock().iter().map(|s| s.revision).collect();
        assert_eq!(revs, vec![5, 0, 6]);
    }
}
