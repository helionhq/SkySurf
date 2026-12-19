use serde::{Deserialize, Serialize};
use std::fmt;

/// Operating mode of Skysurf.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AgentMode {
    /// Autonomous computer use with animated agent cursor, highlights, and safety checkpoints.
    #[default]
    Drive,
    /// Never clicks or types; draws translucent on-screen arrows, circles, spotlights, and callouts.
    Guide,
    /// Plans and narrates actions in the HUD bar without injecting OS input.
    DryRun,
}

impl AgentMode {
    pub fn label(self) -> &'static str {
        match self {
            AgentMode::Drive => "DRIVE",
            AgentMode::Guide => "GUIDE",
            AgentMode::DryRun => "DRY RUN",
        }
    }

    pub fn next(self) -> Self {
        match self {
            AgentMode::Drive => AgentMode::Guide,
            AgentMode::Guide => AgentMode::DryRun,
            AgentMode::DryRun => AgentMode::Drive,
        }
    }
}

impl fmt::Display for AgentMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Anchor position of the floating HUD status bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum BarPosition {
    #[default]
    Top,
    Bottom,
}

/// Axis-aligned rectangle in screen coordinates (physical pixels).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, width: i32, height: i32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub const fn center(&self) -> (i32, i32) {
        (self.x + self.width / 2, self.y + self.height / 2)
    }

    pub const fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.width && py >= self.y && py < self.y + self.height
    }
}

/// Floating-point rectangle for UI rendering and hit testing.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Default)]
pub struct RectF {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl RectF {
    pub const fn new(x: f32, y: f32, width: f32, height: f32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn contains(&self, px: f32, py: f32) -> bool {
        px >= self.x && px <= self.x + self.width && py >= self.y && py <= self.y + self.height
    }
}

/// Information about a physical display monitor.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MonitorInfo {
    pub index: usize,
    pub name: String,
    pub bounds: Rect,
    pub work_area: Rect,
    pub dpi_scale: f32,
    pub is_primary: bool,
}

impl Default for MonitorInfo {
    fn default() -> Self {
        Self {
            index: 0,
            name: "DISPLAY1".to_string(),
            bounds: Rect::new(0, 0, 1920, 1080),
            work_area: Rect::new(0, 0, 1920, 1040),
            dpi_scale: 1.0,
            is_primary: true,
        }
    }
}

/// Captured screen frame ready for vision models and diff comparison.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScreenFrame {
    /// JPEG-encoded bytes (downscaled to configured max dimension for fast upload).
    pub jpeg_bytes: Vec<u8>,
    /// Encoded image width in pixels.
    pub image_width: u32,
    /// Encoded image height in pixels.
    pub image_height: u32,
    /// Physical desktop rectangle represented by this capture (the cropped region when cropped,
    /// or full monitor bounds for a full-screen capture).
    pub capture_bounds: Rect,
    /// Full physical bounds of the actual source monitor from which this frame was captured
    /// (preserved even when the returned image is cropped so UIA and input stay on the exact
    /// monitor that produced the screenshot).
    #[serde(default)]
    pub monitor_bounds: Rect,
    /// Display-layout epoch recorded when this frame was captured, used to reject stale
    /// coordinate commits if a monitor change occurred concurrently.
    #[serde(default)]
    pub display_epoch: u64,
    /// Full virtual desktop bounds across all monitors (used for Win32 absolute coordinates).
    pub virtual_desktop: Rect,
    /// Perceptual grid signature (16x9 = 144 luma samples) for fast frame-diffing.
    pub luma_signature: Vec<u8>,
    /// Capture latency in milliseconds.
    pub capture_ms: u64,
}

impl ScreenFrame {
    pub fn to_base64(&self) -> String {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD.encode(&self.jpeg_bytes)
    }

    pub fn to_data_uri(&self) -> String {
        format!("data:image/jpeg;base64,{}", self.to_base64())
    }
}

/// Interactive UI element extracted from Windows UI Automation (UIA).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UiElement {
    /// Short stable handle for the turn (e.g. "e1", "e2").
    pub id: String,
    pub name: String,
    pub role: String,
    /// Normalized bounding box on the 0..1000 screen grid.
    pub norm_x: u16,
    pub norm_y: u16,
    pub norm_w: u16,
    pub norm_h: u16,
    /// Normalized center point on the 0..1000 screen grid.
    pub center_x: u16,
    pub center_y: u16,
    pub enabled: bool,
    pub focused: bool,
    pub value: Option<String>,
}

/// Visible top-level desktop window metadata.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowInfo {
    pub hwnd: u64,
    pub title: String,
    pub process_name: String,
    pub bounds: Rect,
    pub is_foreground: bool,
    pub is_minimized: bool,
}

/// Combined desktop context snapshot gathered before a planning turn.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DesktopSnapshot {
    pub active_window: Option<WindowInfo>,
    pub open_windows: Vec<WindowInfo>,
    pub monitor: MonitorInfo,
    pub frame: Option<ScreenFrame>,
    pub ui_elements: Vec<UiElement>,
}

impl DesktopSnapshot {
    /// Formats a compact, token-efficient summary of active window + UIA elements for the LLM.
    pub fn format_context_summary(&self) -> String {
        let mut out = String::with_capacity(1024);
        if let Some(win) = &self.active_window {
            out.push_str(&format!(
                "Active Window: \"{}\" (process: {}, bounds: {}x{} at {},{})\n",
                win.title,
                win.process_name,
                win.bounds.width,
                win.bounds.height,
                win.bounds.x,
                win.bounds.y
            ));
        }
        out.push_str(&format!(
            "Screen: {}x{} (DPI {:.0}%)\n",
            self.monitor.bounds.width,
            self.monitor.bounds.height,
            self.monitor.dpi_scale * 100.0
        ));
        if !self.open_windows.is_empty() {
            let titles: Vec<String> = self
                .open_windows
                .iter()
                .take(12)
                .map(|w| format!("{} [{}]", w.title, w.process_name))
                .collect();
            out.push_str(&format!("Open Windows: {}\n", titles.join(" | ")));
        }
        if !self.ui_elements.is_empty() {
            out.push_str("Interactive UI Elements (0..1000 normalized grid center x,y):\n");
            for el in self.ui_elements.iter().take(75) {
                let focus_tag = if el.focused { " [focused]" } else { "" };
                let val_tag = el
                    .value
                    .as_deref()
                    .filter(|v| !v.is_empty())
                    .map(|v| {
                        let truncated: String = v.chars().take(36).collect();
                        format!(" val=\"{}\"", truncated.replace('\n', " "))
                    })
                    .unwrap_or_default();
                let clean_name: String = el.name.chars().take(48).collect();
                out.push_str(&format!(
                    "  [{}] {} \"{}\" @ ({},{}) {}x{}{}{}\n",
                    el.id,
                    el.role,
                    clean_name.replace('\n', " "),
                    el.center_x,
                    el.center_y,
                    el.norm_w,
                    el.norm_h,
                    focus_tag,
                    val_tag
                ));
            }
        }
        out
    }
}

/// Parsed keyboard hotkey specification (e.g., "Alt+Space", "Ctrl+Alt+Space", "Win+Shift+S").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HotkeySpec {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub win: bool,
    /// Canonical key name (e.g., "Space", "S", "F9").
    pub key: String,
    /// Win32 Virtual-Key code (VK_*).
    pub vk_code: u32,
}

impl HotkeySpec {
    pub fn parse(input: &str) -> Result<Self, String> {
        let mut ctrl = false;
        let mut alt = false;
        let mut shift = false;
        let mut win = false;
        let mut key_name: Option<String> = None;

        for raw in input.split('+') {
            let token = raw.trim();
            if token.is_empty() {
                continue;
            }
            match token.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => ctrl = true,
                "alt" | "option" => alt = true,
                "shift" => shift = true,
                "win" | "super" | "meta" | "cmd" => win = true,
                _ => {
                    if key_name.is_some() {
                        return Err(format!("Multiple primary keys in hotkey: {input}"));
                    }
                    key_name = Some(token.to_string());
                }
            }
        }

        let key = key_name.ok_or_else(|| format!("Missing primary key in hotkey: {input}"))?;
        let vk_code = key_name_to_vk(&key)
            .ok_or_else(|| format!("Unsupported key '{key}' in hotkey '{input}'"))?;

        Ok(Self {
            ctrl,
            alt,
            shift,
            win,
            key,
            vk_code,
        })
    }
}

/// Maps common key names to Win32 Virtual-Key (VK_*) codes.
pub fn key_name_to_vk(key: &str) -> Option<u32> {
    let lower = key.trim().to_ascii_lowercase();
    if lower.len() == 1 {
        let ch = lower.as_bytes()[0];
        if ch.is_ascii_lowercase() {
            return Some((ch - b'a' + 0x41) as u32); // VK_A..VK_Z
        }
        if ch.is_ascii_digit() {
            return Some(ch as u32); // VK_0..VK_9
        }
    }
    match lower.as_str() {
        "space" | "spacebar" => Some(0x20),
        "enter" | "return" => Some(0x0D),
        "tab" => Some(0x09),
        "esc" | "escape" => Some(0x1B),
        "backspace" | "bs" => Some(0x08),
        "delete" | "del" => Some(0x2E),
        "insert" | "ins" => Some(0x2D),
        "home" => Some(0x24),
        "end" => Some(0x23),
        "pageup" | "pgup" => Some(0x21),
        "pagedown" | "pgdn" => Some(0x22),
        "up" | "arrowup" => Some(0x26),
        "down" | "arrowdown" => Some(0x28),
        "left" | "arrowleft" => Some(0x25),
        "right" | "arrowright" => Some(0x27),
        "printscreen" | "prtsc" => Some(0x2C),
        "pause" => Some(0x13),
        "capslock" => Some(0x14),
        "ctrl" | "control" => Some(0x11),
        "alt" => Some(0x12),
        "shift" => Some(0x10),
        "win" | "lwin" | "super" | "meta" => Some(0x5B),
        "rwin" => Some(0x5C),
        "f1" => Some(0x70),
        "f2" => Some(0x71),
        "f3" => Some(0x72),
        "f4" => Some(0x73),
        "f5" => Some(0x74),
        "f6" => Some(0x75),
        "f7" => Some(0x76),
        "f8" => Some(0x77),
        "f9" => Some(0x78),
        "f10" => Some(0x79),
        "f11" => Some(0x7A),
        "f12" => Some(0x7B),
        "volume_mute" | "mute" => Some(0xAD),
        "volume_down" => Some(0xAE),
        "volume_up" => Some(0xAF),
        "media_next" => Some(0xB0),
        "media_prev" => Some(0xB1),
        "media_stop" => Some(0xB2),
        "media_play_pause" => Some(0xB3),
        ";" | "semicolon" => Some(0xBA),
        "=" | "plus" | "equal" => Some(0xBB),
        "," | "comma" => Some(0xBC),
        "-" | "minus" => Some(0xBD),
        "." | "period" => Some(0xBE),
        "/" | "slash" => Some(0xBF),
        "`" | "grave" | "tilde" => Some(0xC0),
        "[" | "lbracket" => Some(0xDB),
        "\\" | "backslash" => Some(0xDC),
        "]" | "rbracket" => Some(0xDD),
        "'" | "quote" => Some(0xDE),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hotkeys_correctly() {
        let hk = HotkeySpec::parse("Alt+Space").unwrap();
        assert!(hk.alt && !hk.ctrl && !hk.shift && !hk.win);
        assert_eq!(hk.vk_code, 0x20);

        let hk2 = HotkeySpec::parse("Ctrl+Alt+Shift+S").unwrap();
        assert!(hk2.ctrl && hk2.alt && hk2.shift && !hk2.win);
        assert_eq!(hk2.vk_code, 0x53);

        assert!(HotkeySpec::parse("Ctrl+Alt").is_err());
    }
}
