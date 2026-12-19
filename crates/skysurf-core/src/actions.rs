use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Mouse button for click/drag actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    #[default]
    Left,
    Right,
    Middle,
}

/// Immediate media/audio hardware key actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaCommand {
    VolumeUp,
    VolumeDown,
    VolumeMute,
    PlayPause,
    NextTrack,
    PreviousTrack,
}

/// Immediate window management commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowCommand {
    Minimize,
    Maximize,
    Restore,
    Close,
    SnapLeft,
    SnapRight,
    ShowDesktop,
    SwitchNext,
    LockScreen,
}

/// Visual annotation shapes rendered on the full-screen transparent overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AnnotationKind {
    #[default]
    HighlightBox,
    Circle,
    Arrow,
    Callout,
    Spotlight,
}

/// Semantic color palette for on-screen annotations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AnnotationColor {
    #[default]
    Cyan,
    Amber,
    Emerald,
    Coral,
    Violet,
    White,
}

impl AnnotationColor {
    pub const fn rgba(self) -> [u8; 4] {
        match self {
            AnnotationColor::Cyan => [56, 189, 248, 255],
            AnnotationColor::Amber => [251, 191, 36, 255],
            AnnotationColor::Emerald => [52, 211, 153, 255],
            AnnotationColor::Coral => [251, 113, 133, 255],
            AnnotationColor::Violet => [167, 139, 250, 255],
            AnnotationColor::White => [248, 250, 252, 255],
        }
    }
}

/// A single translucent annotation projected onto the user's desktop.
/// Coordinates use the normalized 0..1000 screen grid so they are DPI-independent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Annotation {
    pub id: String,
    pub kind: AnnotationKind,
    /// Anchor X (0..1000 normalized screen space).
    pub x: f32,
    /// Anchor Y (0..1000 normalized screen space).
    pub y: f32,
    /// Box/spotlight width or circle radius in 0..1000 units.
    pub width: f32,
    /// Box/spotlight height in 0..1000 units.
    pub height: f32,
    /// Arrow destination X (0..1000), if `kind == Arrow`.
    pub to_x: Option<f32>,
    /// Arrow destination Y (0..1000), if `kind == Arrow`.
    pub to_y: Option<f32>,
    /// Optional floating label/callout text.
    pub label: Option<String>,
    pub color: AnnotationColor,
    /// Lifetime in milliseconds before auto-fading (0 = sticky until cleared).
    pub duration_ms: u64,
    /// Creation timestamp (epoch ms) for fade-in/out animations.
    pub created_at_ms: u64,
}

impl Annotation {
    pub fn new(kind: AnnotationKind, x: f32, y: f32) -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            kind,
            x,
            y,
            width: 80.0,
            height: 48.0,
            to_x: None,
            to_y: None,
            label: None,
            color: AnnotationColor::Cyan,
            duration_ms: 15000,
            created_at_ms: now_epoch_ms(),
        }
    }
}

/// Assessed risk level for a proposed tool action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RiskLevel {
    #[default]
    Safe,
    Caution,
    High,
}

/// Unified action vocabulary executed by Skysurf (from Tier-0 fast path, Tier-1 SubQ router, or Tier-2 DeepSeek V4.1 Flash).
/// All screen coordinates `(x, y)` use the normalized `0..=1000` grid relative to the captured monitor.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum AgentAction {
    Click {
        x: f32,
        y: f32,
        #[serde(default)]
        button: MouseButton,
        #[serde(default = "default_clicks")]
        clicks: u8,
        #[serde(default)]
        label: Option<String>,
    },
    MoveMouse {
        x: f32,
        y: f32,
        #[serde(default)]
        label: Option<String>,
    },
    Drag {
        from_x: f32,
        from_y: f32,
        to_x: f32,
        to_y: f32,
        #[serde(default)]
        label: Option<String>,
    },
    TypeText {
        text: String,
        #[serde(default)]
        submit: bool,
    },
    PressKeys {
        /// Key combination such as "ctrl+c", "alt+tab", "win+r", "enter", "esc".
        keys: String,
    },
    Scroll {
        /// Optional normalized X (0..1000). `None` scrolls at the current OS pointer without moving it.
        #[serde(default)]
        x: Option<f32>,
        /// Optional normalized Y (0..1000). `None` scrolls at the current OS pointer without moving it.
        #[serde(default)]
        y: Option<f32>,
        /// Positive scrolls up, negative scrolls down (in notch units, e.g. -5).
        delta_y: i32,
        #[serde(default)]
        delta_x: i32,
    },
    OpenApp {
        name_or_path: String,
        #[serde(default)]
        args: Vec<String>,
    },
    OpenUrl {
        url: String,
    },
    FocusWindow {
        title_query: String,
    },
    ListWindows,
    GetClipboard,
    SetClipboard {
        text: String,
    },
    Annotate {
        kind: AnnotationKind,
        x: f32,
        y: f32,
        #[serde(default = "default_ann_w")]
        width: f32,
        #[serde(default = "default_ann_h")]
        height: f32,
        #[serde(default)]
        to_x: Option<f32>,
        #[serde(default)]
        to_y: Option<f32>,
        #[serde(default)]
        label: Option<String>,
        #[serde(default)]
        color: AnnotationColor,
        /// Optional explicit lifetime in ms (`Some(0)` = sticky until cleared; `None` = use config default).
        #[serde(default)]
        duration_ms: Option<u64>,
    },
    ClearAnnotations,
    ReadScreen {
        #[serde(default)]
        region: Option<[f32; 4]>,
    },
    RunCommand {
        command: String,
        /// "powershell" or "cmd"
        #[serde(default = "default_shell")]
        shell: String,
    },
    MediaControl {
        command: MediaCommand,
        #[serde(default = "default_clicks")]
        repeat: u8,
    },
    WindowControl {
        command: WindowCommand,
    },
    Wait {
        ms: u64,
    },
    Done {
        summary: String,
    },
}

fn default_clicks() -> u8 {
    1
}
fn default_ann_w() -> f32 {
    90.0
}
fn default_ann_h() -> f32 {
    45.0
}
fn default_shell() -> String {
    "powershell".to_string()
}

/// Exact canonical tool names allowed in Guide (annotate-only) mode.
pub const GUIDE_ACTION_NAMES: &[&str] = &[
    "annotate",
    "clear_annotations",
    "read_screen",
    "list_windows",
    "move_mouse",
    "wait",
    "done",
];

impl AgentAction {
    /// Human-friendly short description rendered directly in the floating HUD status bar.
    pub fn hud_label(&self) -> String {
        match self {
            AgentAction::Click {
                x,
                y,
                button,
                clicks,
                label,
            } => {
                let verb = match (button, clicks) {
                    (MouseButton::Right, _) => "Right-clicking",
                    (MouseButton::Middle, _) => "Middle-clicking",
                    (_, 2) => "Double-clicking",
                    _ => "Clicking",
                };
                if let Some(lbl) = label.as_deref().filter(|s| !s.is_empty()) {
                    format!("{verb} \"{lbl}\"")
                } else {
                    format!("{verb} ({:.0}, {:.0})", x, y)
                }
            }
            AgentAction::MoveMouse { x, y, label } => {
                if let Some(lbl) = label.as_deref().filter(|s| !s.is_empty()) {
                    format!("Pointing at \"{lbl}\"")
                } else {
                    format!("Moving cursor ({:.0}, {:.0})", x, y)
                }
            }
            AgentAction::Drag { label, .. } => {
                if let Some(lbl) = label.as_deref().filter(|s| !s.is_empty()) {
                    format!("Dragging \"{lbl}\"")
                } else {
                    "Dragging selection".to_string()
                }
            }
            AgentAction::TypeText { text, submit } => {
                let preview: String = text.chars().take(28).collect();
                let suffix = if text.chars().count() > 28 { "…" } else { "" };
                let enter = if *submit { " ↵" } else { "" };
                format!("Typing \"{preview}{suffix}\"{enter}")
            }
            AgentAction::PressKeys { keys } => format!("Pressing {keys}"),
            AgentAction::Scroll { delta_y, .. } => {
                if *delta_y >= 0 {
                    "Scrolling up".to_string()
                } else {
                    "Scrolling down".to_string()
                }
            }
            AgentAction::OpenApp { name_or_path, .. } => format!("Opening {name_or_path}"),
            AgentAction::OpenUrl { url } => {
                let compact = url
                    .trim_start_matches("https://")
                    .trim_start_matches("http://");
                let preview: String = compact.chars().take(32).collect();
                format!("Opening {preview}")
            }
            AgentAction::FocusWindow { title_query } => format!("Switching to {title_query}"),
            AgentAction::ListWindows => "Listing open windows".to_string(),
            AgentAction::GetClipboard => "Reading clipboard".to_string(),
            AgentAction::SetClipboard { .. } => "Updating clipboard".to_string(),
            AgentAction::Annotate { label, kind, .. } => {
                let shape = match kind {
                    AnnotationKind::HighlightBox => "Highlighting",
                    AnnotationKind::Circle => "Circling",
                    AnnotationKind::Arrow => "Pointing to",
                    AnnotationKind::Callout => "Annotating",
                    AnnotationKind::Spotlight => "Spotlighting",
                };
                if let Some(lbl) = label.as_deref().filter(|s| !s.is_empty()) {
                    format!("{shape}: \"{lbl}\"")
                } else {
                    format!("{shape} element")
                }
            }
            AgentAction::ClearAnnotations => "Clearing screen annotations".to_string(),
            AgentAction::ReadScreen { region } => {
                if region.is_some() {
                    "Inspecting screen region".to_string()
                } else {
                    "Capturing screen".to_string()
                }
            }
            AgentAction::RunCommand { command, .. } => {
                let preview: String = command.chars().take(32).collect();
                format!("Running `{preview}`")
            }
            AgentAction::MediaControl { command, .. } => match command {
                MediaCommand::VolumeUp => "Volume up".to_string(),
                MediaCommand::VolumeDown => "Volume down".to_string(),
                MediaCommand::VolumeMute => "Toggling mute".to_string(),
                MediaCommand::PlayPause => "Play / Pause".to_string(),
                MediaCommand::NextTrack => "Next track".to_string(),
                MediaCommand::PreviousTrack => "Previous track".to_string(),
            },
            AgentAction::WindowControl { command } => match command {
                WindowCommand::Minimize => "Minimizing window".to_string(),
                WindowCommand::Maximize => "Maximizing window".to_string(),
                WindowCommand::Restore => "Restoring window".to_string(),
                WindowCommand::Close => "Closing window".to_string(),
                WindowCommand::SnapLeft => "Snapping window left".to_string(),
                WindowCommand::SnapRight => "Snapping window right".to_string(),
                WindowCommand::ShowDesktop => "Showing desktop".to_string(),
                WindowCommand::SwitchNext => "Switching window".to_string(),
                WindowCommand::LockScreen => "Locking screen".to_string(),
            },
            AgentAction::Wait { ms } => format!("Waiting {ms}ms"),
            AgentAction::Done { summary } => summary.clone(),
        }
    }

    /// Short machine-readable tool category icon key for the HUD renderer.
    pub fn icon_kind(&self) -> &'static str {
        match self {
            AgentAction::Click { .. }
            | AgentAction::MoveMouse { .. }
            | AgentAction::Drag { .. } => "cursor",
            AgentAction::TypeText { .. } | AgentAction::PressKeys { .. } => "keyboard",
            AgentAction::Scroll { .. } => "scroll",
            AgentAction::OpenApp { .. }
            | AgentAction::OpenUrl { .. }
            | AgentAction::FocusWindow { .. }
            | AgentAction::ListWindows
            | AgentAction::WindowControl { .. } => "launch",
            AgentAction::Annotate { .. } | AgentAction::ClearAnnotations => "annotate",
            AgentAction::ReadScreen { .. } => "eye",
            AgentAction::RunCommand { .. } => "terminal",
            AgentAction::MediaControl { .. } => "audio",
            AgentAction::GetClipboard | AgentAction::SetClipboard { .. } => "clipboard",
            AgentAction::Wait { .. } => "clock",
            AgentAction::Done { .. } => "check",
        }
    }

    /// Full, untruncated action description shown during security confirmation prompts so
    /// command targets, paths, and arguments are never hidden behind a short status label.
    pub fn confirmation_summary(&self) -> String {
        match self {
            AgentAction::RunCommand { command, shell } => {
                let compact = command.replace('\r', "").replace('\n', " \\n ");
                format!("Run {shell}: {compact}")
            }
            AgentAction::OpenApp { name_or_path, args } => {
                if args.is_empty() {
                    format!("Open app {name_or_path:?}")
                } else {
                    let formatted_args = args
                        .iter()
                        .map(|a| format!("{a:?}"))
                        .collect::<Vec<_>>()
                        .join(" ");
                    format!("Open app {name_or_path:?} args=[{formatted_args}]")
                }
            }
            AgentAction::Click {
                x,
                y,
                button,
                clicks,
                label,
            } => {
                let verb = match (button, clicks) {
                    (MouseButton::Right, _) => "Right-click",
                    (MouseButton::Middle, _) => "Middle-click",
                    (_, 2) => "Double-click",
                    _ => "Click",
                };
                if let Some(lbl) = label.as_deref().filter(|s| !s.trim().is_empty()) {
                    format!("{verb} \"{lbl}\" at ({:.0}, {:.0})", x, y)
                } else {
                    format!("{verb} unlabeled control at ({:.0}, {:.0})", x, y)
                }
            }
            AgentAction::TypeText { text, submit } => {
                let visible = text.replace('\r', "\\r").replace('\n', "\\n");
                let pasted = text.chars().count() > 80;
                let has_lf = text.contains('\n');
                match (*submit, pasted, has_lf) {
                    (true, true, _) => format!("Paste and press Enter: \"{visible}\""),
                    (true, false, _) => format!("Type and press Enter: \"{visible}\""),
                    (false, true, true) => {
                        format!("Paste multiline text (no Enter): \"{visible}\"")
                    }
                    (false, true, false) => format!("Paste \"{visible}\""),
                    (false, false, true) => {
                        format!("Type text with Enter (line break): \"{visible}\"")
                    }
                    (false, false, false) => format!("Type \"{visible}\""),
                }
            }
            AgentAction::PressKeys { keys } => format!("Press keys {keys}"),
            AgentAction::WindowControl { command } => match command {
                WindowCommand::Close => "Close active window".to_string(),
                WindowCommand::LockScreen => "Lock Windows session".to_string(),
                _ => self.hud_label(),
            },
            _ => self.hud_label(),
        }
    }

    /// Canonical snake_case tool name corresponding to this action.
    pub fn canonical_tool_name(&self) -> &'static str {
        match self {
            AgentAction::Click { .. } => "click",
            AgentAction::MoveMouse { .. } => "move_mouse",
            AgentAction::Drag { .. } => "drag",
            AgentAction::TypeText { .. } => "type_text",
            AgentAction::PressKeys { .. } => "press_keys",
            AgentAction::Scroll { .. } => "scroll",
            AgentAction::OpenApp { .. } => "open_app",
            AgentAction::OpenUrl { .. } => "open_url",
            AgentAction::FocusWindow { .. } => "focus_window",
            AgentAction::ListWindows => "list_windows",
            AgentAction::GetClipboard => "get_clipboard",
            AgentAction::SetClipboard { .. } => "set_clipboard",
            AgentAction::Annotate { .. } => "annotate",
            AgentAction::ClearAnnotations => "clear_annotations",
            AgentAction::ReadScreen { .. } => "read_screen",
            AgentAction::RunCommand { .. } => "run_command",
            AgentAction::MediaControl { .. } => "media_control",
            AgentAction::WindowControl { .. } => "window_control",
            AgentAction::Wait { .. } => "wait",
            AgentAction::Done { .. } => "done",
        }
    }

    /// True if this action is part of the explicitly advertised Guide-mode tool set.
    pub fn is_allowed_in_guide(&self) -> bool {
        GUIDE_ACTION_NAMES.contains(&self.canonical_tool_name())
    }

    /// Returns true if this action mutates system state (blocked in Guide and DryRun modes).
    pub fn mutates_desktop(&self) -> bool {
        !matches!(
            self,
            AgentAction::Annotate { .. }
                | AgentAction::ClearAnnotations
                | AgentAction::ReadScreen { .. }
                | AgentAction::ListWindows
                | AgentAction::GetClipboard
                | AgentAction::Wait { .. }
                | AgentAction::Done { .. }
                | AgentAction::MoveMouse { .. }
        )
    }
}

/// Execution outcome returned back into the agent loop.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActionOutcome {
    pub ok: bool,
    pub message: String,
    /// Optional structured payload (e.g., window list, clipboard contents, command stdout).
    pub data: Option<serde_json::Value>,
    /// Execution latency in milliseconds.
    pub elapsed_ms: u64,
    /// Whether this action requires capturing a fresh screenshot before the next LLM turn.
    pub needs_refresh_screenshot: bool,
}

impl ActionOutcome {
    pub fn success(message: impl Into<String>, elapsed_ms: u64) -> Self {
        Self {
            ok: true,
            message: message.into(),
            data: None,
            elapsed_ms,
            needs_refresh_screenshot: true,
        }
    }

    pub fn success_no_refresh(message: impl Into<String>, elapsed_ms: u64) -> Self {
        Self {
            ok: true,
            message: message.into(),
            data: None,
            elapsed_ms,
            needs_refresh_screenshot: false,
        }
    }

    pub fn failure(message: impl Into<String>, elapsed_ms: u64) -> Self {
        Self {
            ok: false,
            message: message.into(),
            data: None,
            elapsed_ms,
            needs_refresh_screenshot: false,
        }
    }
}

pub fn now_epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
